//! Implements Cursor analytics endpoints and event handling.
use axum::{
    body::{Body, Bytes},
    extract::Extension,
    http::{header, HeaderValue, Request, Response, StatusCode},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::{BufMut, BytesMut};
use prost::Message;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::{api::cursor::proxy, Error, Result};

pub const BOOTSTRAP_STATSIG_PATH: &str = "/aiserver.v1.AnalyticsService/BootstrapStatsig";
const AGENT_RETRIES_GATE: &str = "nal_agent_retries";
/// Cursor's renderer picks the agent runtime with
/// `checkFeatureGate("agent_host_local_loop") ? "agent_host_local_loop" : "agent_host"`
/// (see `V1r` in the workbench bundle). On the local-loop runtime the harness speaks
/// `aiserver.v1.InferenceService/RunInference` (bidi) for the server->client stream and
/// pushes `RunInferenceRunRequest` frames through `BidiAppend`. This server implements
/// the `agent.v1.AgentService` runtime instead (`Run`/`RunSSE` + `BidiAppend`), so the
/// gate has to stay closed: with it open the run starts, the model answers, and every
/// frame is written to a stream nobody reads, which is what the client reports as
/// "No first token received within Ns".
const LOCAL_LOOP_GATE: &str = "agent_host_local_loop";
/// The "Agents window" (internally `molten`) runs turns in a separate
/// `agent-host-daemon` process instead of the extension host. That daemon does not
/// read Electron's `http.proxy`; it only honours `HTTPS_PROXY` from its own
/// environment, which a user-launched Cursor never has. Its requests therefore go
/// straight to the Cursor backend, carrying this server's opaque model id, and the
/// backend answers `ERROR_BAD_MODEL_NAME` ("Model Not Available / Unknown model ID").
/// The proxy port is chosen at runtime, so an environment variable cannot be pinned
/// either. Keeping the gate closed keeps turns on the extension host, which does
/// respect `http.proxy`.
const MOLTEN_WINDOW_GATE: &str = "molten_agents_window";
const LOCAL_RULE: &str = "local_enabled";

#[derive(Clone, PartialEq, Message)]
struct BootstrapStatsigResponse {
    #[prost(string, tag = "1")]
    config: String,
    #[prost(uint64, tag = "2")]
    generated_at_ms: u64,
}

pub async fn bootstrap_statsig(
    Extension(upstream): Extension<proxy::CursorProxy>,
    request: Request<Body>,
) -> Result<Response<Body>> {
    match proxy::forward_buffered(&upstream, request).await {
        Ok(response) if response.status.is_success() => match patch_upstream(response) {
            Ok(response) => Ok(response),
            Err(error) => {
                tracing::warn!(%error, "Cursor Statsig bootstrap was invalid; using local bootstrap");
                local_response()
            }
        },
        Ok(response) => {
            tracing::warn!(status = %response.status, "Cursor Statsig bootstrap was rejected; using local bootstrap");
            local_response()
        }
        Err(error) => {
            tracing::warn!(%error, "Cursor Statsig bootstrap was unavailable; using local bootstrap");
            local_response()
        }
    }
}

fn patch_upstream(response: proxy::BufferedResponse) -> Result<Response<Body>> {
    let (framed, payload) = unary_payload(&response.body)?;
    let mut message = BootstrapStatsigResponse::decode(payload)?;
    let mut config = serde_json::from_str::<Value>(&message.config)?;
    patch_gates(&mut config)?;
    message.config = serde_json::to_string(&config)?;
    Ok(response.with_body(encode_unary(&message, framed)))
}

fn local_response() -> Result<Response<Body>> {
    let generated_at_ms = chrono::Utc::now().timestamp_millis() as u64;
    let mut config = json!({
        "feature_gates": {},
        "dynamic_configs": {},
        "layer_configs": {},
        "user": {
            "userID": "local_ultra",
            "customIDs": { "localUserID": "local_ultra" }
        },
        "has_updates": true,
        "hash_used": "none",
        "sdkParams": {
            "stableID": "local_ultra",
            "disableDiagnosticsLogging": true
        },
        "time": generated_at_ms
    });
    patch_gates(&mut config)?;
    let message = BootstrapStatsigResponse {
        config: serde_json::to_string(&config)?,
        generated_at_ms,
    };
    let body = message.encode_to_vec();
    let mut response = Response::new(Body::from(body.clone()));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/proto"),
    );
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        body.len()
            .to_string()
            .parse()
            .expect("body length is a valid header value"),
    );
    Ok(response)
}

/// Gates this server depends on: agent retries stay on, the local-loop agent runtime
/// stays off so the harness keeps using the `agent.v1.AgentService` stream this server
/// serves, and the Agents window stays off so turns keep running in the extension
/// host (the only place that honours `http.proxy`).
const MANAGED_GATES: [(&str, bool); 3] = [
    (AGENT_RETRIES_GATE, true),
    (LOCAL_LOOP_GATE, false),
    (MOLTEN_WINDOW_GATE, false),
];

fn patch_gates(config: &mut Value) -> Result<()> {
    let keys: Vec<(String, bool)> = MANAGED_GATES
        .iter()
        .map(|(name, value)| (statsig_key(config, name), *value))
        .collect();
    let root = config
        .as_object_mut()
        .ok_or_else(|| Error::Protocol("Statsig bootstrap config must be an object".into()))?;
    let gates = root
        .entry("feature_gates")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| Error::Protocol("Statsig feature_gates must be an object".into()))?;
    for (key, value) in &keys {
        gates.insert(key.clone(), gate(key, *value));
    }
    tracing::info!(
        agent_retries_gate = %keys[0].0,
        local_loop_gate = %keys[1].0,
        molten_window_gate = %keys[2].0,
        "patched Statsig gates: agent retries on, local-loop runtime and Agents window off"
    );
    Ok(())
}

fn statsig_key(config: &Value, name: &str) -> String {
    match config.get("hash_used").and_then(Value::as_str) {
        Some("djb2") => djb2(name),
        Some("sha256") => STANDARD.encode(Sha256::digest(name.as_bytes())),
        _ => name.to_owned(),
    }
}

fn djb2(value: &str) -> String {
    value
        .encode_utf16()
        .fold(0_u32, |hash, character| {
            hash.wrapping_mul(31).wrapping_add(u32::from(character))
        })
        .to_string()
}

fn gate(name: &str, value: bool) -> Value {
    json!({
        "name": name,
        "value": value,
        "rule_id": LOCAL_RULE,
        "ruleID": LOCAL_RULE,
        "group_name": LOCAL_RULE,
        "groupName": LOCAL_RULE,
        "secondary_exposures": [],
        "secondaryExposures": [],
        "undelegated_secondary_exposures": [],
        "undelegatedSecondaryExposures": [],
        "is_device_based": false,
        "isDeviceBased": false,
        "id_type": "userID",
        "idType": "userID"
    })
}

fn unary_payload(body: &Bytes) -> Result<(bool, &[u8])> {
    if body.len() < 5 {
        return Ok((false, body));
    }
    let flags = body[0];
    let length = u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize;
    if length != body.len() - 5 {
        return Ok((false, body));
    }
    if flags != 0 {
        return Err(Error::Protocol(format!(
            "cannot patch compressed or terminal Statsig frame: flags={flags}"
        )));
    }
    Ok((true, &body[5..]))
}

fn encode_unary(message: &impl Message, framed: bool) -> Bytes {
    let payload = message.encode_to_vec();
    if !framed {
        return Bytes::from(payload);
    }
    let mut output = BytesMut::with_capacity(5 + payload.len());
    output.put_u8(0);
    output.put_u32(payload.len() as u32);
    output.extend_from_slice(&payload);
    output.freeze()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate_value(config: &Value, key: &str) -> Value {
        config["feature_gates"]
            .as_object()
            .and_then(|gates| gates.get(key))
            .unwrap_or_else(|| panic!("gate {key} missing"))["value"]
            .clone()
    }

    #[test]
    fn patched_gates_disable_both_non_extension_runtimes() {
        let mut config = json!({ "hash_used": "djb2", "feature_gates": {} });
        patch_gates(&mut config).expect("gates are patched");
        assert_eq!(gate_value(&config, &djb2(AGENT_RETRIES_GATE)), json!(true));
        assert_eq!(gate_value(&config, &djb2(LOCAL_LOOP_GATE)), json!(false));
        assert_eq!(gate_value(&config, &djb2(MOLTEN_WINDOW_GATE)), json!(false));
        assert_eq!(
            hash_used_gate_name(&config, &djb2(MOLTEN_WINDOW_GATE)),
            djb2(MOLTEN_WINDOW_GATE)
        );
    }

    #[test]
    fn patched_gates_keep_plain_names_when_hashing_is_unknown() {
        let mut config = json!({ "hash_used": "none", "feature_gates": {} });
        patch_gates(&mut config).expect("gates are patched");
        assert_eq!(gate_value(&config, MOLTEN_WINDOW_GATE), json!(false));
        assert_eq!(gate_value(&config, LOCAL_LOOP_GATE), json!(false));
    }

    fn hash_used_gate_name(config: &Value, key: &str) -> String {
        config["feature_gates"]
            .as_object()
            .and_then(|gates| gates.get(key))
            .map(|gate| gate["name"].as_str().unwrap_or_default().to_owned())
            .unwrap_or_default()
    }
}
