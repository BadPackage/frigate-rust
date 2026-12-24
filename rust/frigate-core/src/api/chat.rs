use std::collections::{HashMap, HashSet};

use axum::body::Body;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::genai::ChatToolCall;
use crate::genai::chat::{system_prompt, tool_definitions};
use crate::genai::monitor::WatchJob;

use super::auth::{get_current_user, random_hex, require_camera_access, require_role};
use super::chat_tools;
use super::state::{ApiState, json_error};

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/chat/tools", get(get_chat_tools))
        .route("/chat/execute", post(execute_chat_tool))
        .route("/chat/completion", post(chat_completion))
        .route(
            "/vlm/monitor",
            get(get_vlm_monitor)
                .post(start_vlm_monitor)
                .delete(stop_vlm_monitor),
        )
}

async fn get_chat_tools(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    let tools = state.full_config.read().map(|c| tool_definitions(&c));
    Json(json!({ "tools": tools.unwrap_or_default() })).into_response()
}

#[derive(Deserialize)]
struct ExecuteToolBody {
    tool_name: String,
    #[serde(default)]
    arguments: Value,
}

async fn execute_chat_tool(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<ExecuteToolBody>,
) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        chat_tools::execute(&st, &headers, &body.tool_name, &body.arguments).map(|out| out.value)
    })
    .await;
    match res {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(e)) => json_error(StatusCode::BAD_REQUEST, e),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct ChatCompletionRequest {
    messages: Vec<Value>,
    #[serde(default = "default_max_iters")]
    max_tool_iterations: usize,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    tool_decisions: HashMap<String, String>,
}

fn default_max_iters() -> usize {
    5
}

/// The tool calls of a conversation that was paused for approval.
fn tool_calls_from_tail(messages: &[Value]) -> Option<Vec<ChatToolCall>> {
    let tail = messages.last().filter(|m| m["role"] == "assistant")?;
    let calls: Vec<ChatToolCall> = tail["tool_calls"]
        .as_array()?
        .iter()
        .filter_map(|tc| {
            let function = &tc["function"];
            let arguments = match &function["arguments"] {
                Value::String(raw) => serde_json::from_str(raw).unwrap_or_else(|_| json!({})),
                other => other.clone(),
            };
            Some(ChatToolCall {
                id: tc["id"].as_str()?.to_string(),
                name: function["name"].as_str()?.to_string(),
                arguments,
                thought_signature: tc["thought_signature"].as_str().map(String::from),
            })
        })
        .collect();
    (!calls.is_empty()).then_some(calls)
}

async fn chat_completion(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<ChatCompletionRequest>,
) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    let Some((_name, _pcfg, client)) = state.genai.client_for_role("chat") else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "GenAI chat provider is not configured",
        );
    };

    let (tools, system) = match state.full_config.read() {
        Ok(config) => (tool_definitions(&config), system_prompt(&config)),
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let write_tools: HashSet<String> = tools
        .iter()
        .filter(|t| t.get("access").and_then(Value::as_str) == Some("write"))
        .filter_map(|t| {
            t.get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .map(String::from)
        })
        .collect();

    let max_iters = body.max_tool_iterations.clamp(1, 10);
    let st = state.clone();
    let want_stream = body.stream;
    let decisions = body.tool_decisions;
    let mut messages = body.messages;
    // the client sends it back on later turns, so the prompt stays the same
    if messages.first().is_none_or(|m| m["role"] != "system") {
        messages.insert(0, json!({ "role": "system", "content": system }));
    }

    let run = tokio::task::spawn_blocking(move || -> Result<(Value, Vec<Value>, usize), String> {
        let mut all_tool_calls = Vec::new();
        let mut last_msg = json!({
            "role": "assistant",
            "content": "",
            "reasoning": Value::Null,
            "tool_calls": [],
        });
        let mut finish_reason = "stop".to_string();
        let mut iters = 0usize;

        let mut resumed = tool_calls_from_tail(&messages);
        for _ in 0..max_iters {
            let calls = match resumed.take() {
                Some(calls) => calls,
                None => {
                    iters += 1;
                    let res = client.chat_with_tools(&messages, &tools, Some("auto"))?;
                    finish_reason = res.finish_reason.clone();
                    let calls: Vec<ChatToolCall> = res
                        .tool_calls
                        .into_iter()
                        .map(|tc| ChatToolCall {
                            id: random_hex(5),
                            ..tc
                        })
                        .collect();
                    let tool_calls: Vec<Value> = calls
                        .iter()
                        .map(|tc| {
                            let mut call = json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": tc.arguments.to_string(),
                                }
                            });
                            if let Some(signature) = &tc.thought_signature {
                                call["thought_signature"] = json!(signature);
                            }
                            call
                        })
                        .collect();
                    last_msg = json!({
                        "role": "assistant",
                        "content": res.content.unwrap_or_default(),
                        "reasoning": res.reasoning,
                        "tool_calls": tool_calls,
                    });
                    messages.push(last_msg.clone());
                    calls
                }
            };
            if calls.is_empty() {
                break;
            }

            let pending_write: Vec<Value> = calls
                .iter()
                .filter(|tc| write_tools.contains(&tc.name) && !decisions.contains_key(&tc.id))
                .map(|tc| json!({ "id": tc.id, "name": tc.name, "arguments": tc.arguments }))
                .collect();
            if !pending_write.is_empty() {
                return Ok((
                    json!({
                        "approval_required": pending_write,
                        "message": last_msg,
                        "finish_reason": "approval_required",
                        "tool_iterations": iters,
                        "tool_calls": all_tool_calls,
                        "messages": messages,
                    }),
                    all_tool_calls,
                    iters,
                ));
            }

            let mut rejected = Vec::new();
            let mut images = Vec::new();
            for tc in calls {
                let allowed = !write_tools.contains(&tc.name)
                    || decisions.get(&tc.id).is_some_and(|d| d == "approve");
                let out_val = if allowed {
                    match chat_tools::execute(&st, &headers, &tc.name, &tc.arguments) {
                        Ok(out) => {
                            images.extend(out.image);
                            match &out.value {
                                Value::Array(events) if tc.name == "search_objects" => {
                                    events.iter().map(chat_tools::brief).collect()
                                }
                                _ => out.value,
                            }
                        }
                        Err(e) => json!({ "error": e }),
                    }
                } else {
                    rejected.push(tc.name.replace('_', " "));
                    json!({ "rejected": true })
                };
                all_tool_calls.push(json!({
                    "id": tc.id,
                    "name": tc.name,
                    "arguments": tc.arguments,
                    "result": out_val,
                }));
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": tc.id,
                    "name": tc.name,
                    "content": out_val.to_string(),
                }));
            }
            for (caption, url) in images {
                messages.push(json!({
                    "role": "user",
                    "content": [
                        { "type": "text", "text": caption },
                        { "type": "image_url", "image_url": { "url": url } },
                    ],
                }));
            }
            if !rejected.is_empty() {
                // List content keeps the UI from showing this as typed by the user.
                messages.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "text",
                        "text": format!(
                            "I do not want to proceed with the {} call. Ask me for clarification \
                             or suggest adjustments instead of running it.",
                            rejected.join(", ")
                        ),
                    }],
                }));
            }
        }

        Ok((
            json!({
                "message": last_msg,
                "finish_reason": finish_reason,
                "tool_iterations": iters,
                "tool_calls": all_tool_calls,
                "messages": messages,
            }),
            all_tool_calls,
            iters,
        ))
    })
    .await;

    match run {
        Ok(Ok((result, _, _))) => {
            if !want_stream {
                return Json(result).into_response();
            }
            let mut ndjson = String::new();
            if let Some(pending) = result.get("approval_required") {
                ndjson.push_str(&format!(
                    "{}\n",
                    json!({ "type": "approval_required", "tool_calls": pending })
                ));
            } else {
                if let Some(r) = result["message"]["reasoning"].as_str()
                    && !r.is_empty()
                {
                    ndjson.push_str(&format!("{}\n", json!({ "type": "reasoning", "delta": r })));
                }
                if let Some(c) = result["message"]["content"].as_str()
                    && !c.is_empty()
                {
                    ndjson.push_str(&format!("{}\n", json!({ "type": "content", "delta": c })));
                }
            }
            ndjson.push_str(&format!(
                "{}\n",
                json!({ "type": "messages", "messages": result["messages"] })
            ));
            ndjson.push_str(&format!("{}\n", json!({ "type": "done" })));
            let mut resp = Response::new(Body::from(ndjson));
            resp.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/x-ndjson"),
            );
            resp.headers_mut()
                .insert("x-accel-buffering", HeaderValue::from_static("no"));
            resp
        }
        Ok(Err(e)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

const MAX_WATCH_MINUTES: u32 = 1440;
pub(super) const NO_CHAT_PROVIDER: &str = "No GenAI provider is assigned the chat role";

#[derive(Deserialize)]
pub(super) struct VlmMonitorBody {
    pub camera: String,
    pub condition: String,
    #[serde(default = "default_vlm_dur")]
    max_duration_minutes: u32,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    pub zones: Vec<String>,
}

fn default_vlm_dur() -> u32 {
    60
}

async fn start_vlm_monitor(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<VlmMonitorBody>,
) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    if !cfg.cameras.contains_key(&body.camera) {
        return json_error(StatusCode::NOT_FOUND, "Camera not found");
    }
    if let Err(resp) = require_camera_access(&headers, &cfg, &body.camera) {
        return resp;
    }
    if state.genai.client_for_role("chat").is_none() {
        return json_error(StatusCode::BAD_REQUEST, NO_CHAT_PROVIDER);
    }
    let username = get_current_user(&headers).map_or(String::new(), |(name, _)| name);
    match start_watch(&state, body, username) {
        Ok(id) => (
            StatusCode::CREATED,
            Json(json!({ "success": true, "job_id": id })),
        )
            .into_response(),
        Err(e) => json_error(StatusCode::CONFLICT, e),
    }
}

pub(super) fn start_watch(
    state: &ApiState,
    body: VlmMonitorBody,
    username: String,
) -> Result<String, String> {
    let job = WatchJob {
        camera: body.camera,
        condition: body.condition,
        max_duration_minutes: body.max_duration_minutes.clamp(1, MAX_WATCH_MINUTES),
        labels: body.labels,
        zones: body.zones,
        username,
        ..WatchJob::default()
    };
    let started = state.genai.monitor.start(state, job);
    started.map_err(|id| {
        format!("A watch job is already running (id={id}). Cancel it before starting a new one.")
    })
}

async fn get_vlm_monitor(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    match state.genai.monitor.job() {
        Some(job) => {
            let mut v = serde_json::to_value(job).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("active".to_string(), json!(true));
            }
            Json(v).into_response()
        }
        None => Json(json!({ "active": false })).into_response(),
    }
}

async fn stop_vlm_monitor(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    if !state.genai.monitor.stop() {
        return json_error(StatusCode::NOT_FOUND, "No active VLM watch job");
    }
    Json(json!({ "success": true })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paused_conversation_resumes_with_its_own_calls() {
        let assistant = json!({
            "role": "assistant",
            "tool_calls": [{
                "id": "abc",
                "type": "function",
                "function": { "name": "set_camera_state", "arguments": "{\"camera\":\"front\"}" },
            }],
        });
        let calls = tool_calls_from_tail(&[json!({"role": "user"}), assistant.clone()]).unwrap();
        assert_eq!(calls[0].id, "abc");
        assert_eq!(calls[0].arguments["camera"], "front");
        assert!(tool_calls_from_tail(&[assistant, json!({"role": "tool"})]).is_none());
    }
}
