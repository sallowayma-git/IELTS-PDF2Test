//! Responses wire adapter. Domain validators continue to consume the same
//! normalized completion envelope as Chat Completions.
use crate::CommandResult;
use serde_json::{json, Value};

pub(crate) fn is_oauth(profile: &Value) -> bool {
    profile["authMode"] == "chatgpt_oauth"
}
pub(crate) fn is_responses(profile: &Value) -> bool {
    profile["protocol"] == "responses"
}
pub(crate) fn validate_profile(profile: &Value) -> CommandResult<()> {
    if !matches!(
        profile["protocol"].as_str().unwrap_or("chat_completions"),
        "chat_completions" | "responses"
    ) {
        return Err("llm_protocol_unsupported".into());
    }
    if !matches!(
        profile["authMode"].as_str().unwrap_or("api_key"),
        "api_key" | "chatgpt_oauth"
    ) {
        return Err("llm_auth_mode_unsupported".into());
    }
    if is_oauth(profile)
        && (!is_responses(profile)
            || profile["provider"] != "OpenAiCompatible"
            || profile["baseUrl"]
                .as_str()
                .unwrap_or("")
                .trim_end_matches('/')
                != crate::chatgpt_auth::API)
    {
        return Err("chatgpt_requires_official_responses_endpoint".into());
    }
    Ok(())
}

pub(crate) fn encode(chat: &Value, subscription: bool) -> CommandResult<Value> {
    let mut input = Vec::new();
    for message in chat["messages"].as_array().ok_or("llm_messages_missing")? {
        let role = message["role"].as_str().unwrap_or("user");
        let mut parts = Vec::new();
        let text_type = if role == "assistant" {
            "output_text"
        } else {
            "input_text"
        };
        match &message["content"] {
            Value::String(text) => parts.push(json!({"type":text_type,"text":text})),
            Value::Array(content) => {
                for part in content {
                    parts.push(match part["type"].as_str() {
                        Some("text") => json!({"type":text_type,"text":part["text"]}),
                        Some("image_url") => {
                            let mut image =
                                json!({"type":"input_image","image_url":part["image_url"]["url"]});
                            if let Some(detail) = part["image_url"].get("detail") {
                                image["detail"] = detail.clone();
                            }
                            image
                        }
                        Some("file") => {
                            let mut file = part["file"].clone();
                            file["type"] = json!("input_file");
                            file
                        }
                        _ => return Err("llm_responses_unsupported_content".into()),
                    });
                }
            }
            _ => return Err("llm_responses_invalid_content".into()),
        }
        input.push(json!({"type":"message","role":if subscription && role == "system" {"developer"} else {role},"content":parts}));
    }
    let mut body = json!({"model":chat["model"],"input":input,"store":false,"stream":true});
    if let Some(format) = chat.get("response_format") {
        body["text"] = json!({"format":format});
    }
    if subscription {
        body["instructions"] =
            json!("Follow the developer instructions and return only the requested result.");
        body["tool_choice"] = json!("auto");
        body["parallel_tool_calls"] = json!(true);
        if chat
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .is_some_and(|e| e != "none")
        {
            body["include"] = json!(["reasoning.encrypted_content"]);
        }
    } else {
        if let Some(cap) = chat.get("max_tokens") {
            body["max_output_tokens"] = cap.clone();
        }
        if let Some(temperature) = chat.get("temperature") {
            body["temperature"] = temperature.clone();
        }
    }
    if let Some(effort) = chat.get("reasoning_effort") {
        body["reasoning"] = json!({"effort":effort});
    }
    Ok(body)
}

pub(crate) fn usage(response: &Value) -> Value {
    let u = &response["usage"];
    json!({"prompt_tokens":u["input_tokens"],"completion_tokens":u["output_tokens"],
        "total_tokens":u["total_tokens"],"prompt_tokens_details":{"cached_tokens":u["input_tokens_details"]["cached_tokens"]}})
}

pub(crate) fn normalize(response: &Value) -> CommandResult<Value> {
    match response["status"].as_str() {
        Some("completed") => {}
        Some("incomplete") => return Err("llm_output_truncated:responses_incomplete".into()),
        _ => {
            return Err(format!(
                "llm_responses_failed:{}",
                response.get("error").unwrap_or(&Value::Null)
            ))
        }
    }
    let mut text = String::new();
    for item in response["output"]
        .as_array()
        .ok_or("llm_responses_output_missing")?
    {
        if item["type"] != "message" || item["phase"] == "commentary" {
            continue;
        }
        for part in item["content"]
            .as_array()
            .ok_or("llm_responses_content_missing")?
        {
            match part["type"].as_str() {
                Some("output_text") => {
                    text.push_str(part["text"].as_str().ok_or("llm_responses_text_invalid")?)
                }
                Some("refusal") => return Err("llm_response_refused".into()),
                _ => {}
            }
        }
    }
    if text.trim().is_empty() {
        return Err("llm_empty_content".into());
    }
    Ok(
        json!({"choices":[{"message":{"content":text},"finish_reason":"stop"}],"usage":usage(response)}),
    )
}

/// Some gateways stream SSE without the `text/event-stream` content type.
pub(crate) fn looks_like_sse(text: &str) -> bool {
    let head = text.trim_start_matches('\u{feff}').trim_start();
    ["data:", "event:", ":"].iter().any(|p| head.starts_with(p))
}

/// Consume complete SSE frames, including CRLF and multiline data. Never infer
/// success from deltas, [DONE], or a socket closing without a terminal event.
pub(crate) fn decode(text: &str, sse: bool) -> CommandResult<Value> {
    if !sse {
        return serde_json::from_str(text).map_err(|_| "llm_responses_invalid_json".into());
    }
    let normalized = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut completed: Option<Value> = None;
    // With `store:false` the ChatGPT backend can finish with an empty `output`
    // and deliver items only as `response.output_item.done` (codex-rs reads
    // nothing else). Keyed by output_index so a repeated event cannot duplicate.
    let mut items = std::collections::BTreeMap::new();
    for frame in normalized.split("\n\n") {
        let data = frame
            .lines()
            .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
            .collect::<Vec<_>>()
            .join("\n");
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let event: Value =
            serde_json::from_str(&data).map_err(|_| "llm_responses_invalid_event")?;
        match event["type"].as_str() {
            Some("response.completed") => completed = Some(event["response"].clone()),
            Some("response.output_item.done") if event["item"].is_object() => {
                let index = event["output_index"].as_u64().unwrap_or_else(|| {
                    let id = &event["item"]["id"];
                    items
                        .iter()
                        .find(|(_, item): &(&u64, &Value)| !id.is_null() && &item["id"] == id)
                        .map(|(index, _)| *index)
                        .unwrap_or(items.len() as u64)
                });
                items.insert(index, event["item"].clone());
            }
            Some("response.failed" | "response.incomplete") => return Ok(event["response"].clone()),
            Some("error") => {
                return Err(format!(
                    "llm_responses_error:{}",
                    event.get("error").unwrap_or(&event)
                ))
            }
            _ => {}
        }
    }
    let mut completed = completed.ok_or("llm_responses_stream_interrupted")?;
    if completed.is_object()
        && !items.is_empty()
        && completed["output"].as_array().is_none_or(Vec::is_empty)
    {
        completed["output"] = Value::Array(items.into_values().collect());
    }
    Ok(completed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn maps_media_format_and_subscription_capabilities() {
        let chat = json!({"model":"model","max_tokens":30,"temperature":0,"response_format":{"type":"json_object"},"messages":[
            {"role":"system","content":"rules"},{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AA"}},{"type":"file","file":{"filename":"a.pdf","file_data":"data:application/pdf;base64,AA"}}]}]});
        let api = encode(&chat, false).unwrap();
        assert_eq!(api["max_output_tokens"], 30);
        assert_eq!(api["text"]["format"]["type"], "json_object");
        assert_eq!(api["input"][1]["content"][0]["type"], "input_image");
        assert_eq!(api["input"][1]["content"][1]["type"], "input_file");
        let oauth = encode(&chat, true).unwrap();
        assert!(oauth.get("max_output_tokens").is_none());
        assert!(oauth.get("temperature").is_none());
        assert!(oauth["instructions"].is_string());
        assert_eq!(oauth["stream"], true);
        assert_eq!(oauth["store"], false);
        assert_eq!(oauth["input"][0]["role"], "developer");
    }
    #[test]
    fn output_items_fill_an_empty_completed_output_without_duplicates() {
        let item = json!({"type":"response.output_item.done","output_index":0,"item":{"id":"m","type":"message","content":[{"type":"output_text","text":"{}"}]}});
        let done = |output: Value| json!({"type":"response.completed","response":{"status":"completed","output":output}});
        let text = |events: &[&Value]| {
            let stream: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
            normalize(&decode(&stream, true).unwrap()).map(|v| v["choices"][0]["message"]["content"].clone())
        };
        for output in [json!([]), Value::Null] {
            assert_eq!(text(&[&item, &item, &done(output)]).unwrap(), "{}");
        }
        assert_eq!(text(&[&item, &done(json!([item["item"]]))]).unwrap(), "{}");
        assert!(decode(&format!("data: {item}\n\n"), true).is_err());
    }
    #[test]
    fn terminal_response_required_and_reasoning_excluded() {
        assert!(decode(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{}\"}\n\ndata: [DONE]\n\n",
            true
        )
        .is_err());
        let response = json!({"status":"completed","usage":{"input_tokens":12,"output_tokens":3,"total_tokens":15},"output":[{"type":"message","phase":"commentary","content":[{"type":"output_text","text":"Checking"}]},{"type":"reasoning","summary":[{"text":"private"}]},{"type":"message","content":[{"type":"output_text","text":"{}"}]}]});
        let stream = format!(
            "data: {}\r\n\r\n",
            json!({"type":"response.completed","response":response})
        );
        let result = normalize(&decode(&stream, true).unwrap()).unwrap();
        assert_eq!(result["choices"][0]["message"]["content"], "{}");
        assert_eq!(result["usage"]["prompt_tokens"], 12);
        assert!(normalize(&json!({"status":"incomplete"}))
            .unwrap_err()
            .contains("truncated"));
        assert!(normalize(&json!({"status":"completed","output":[{"type":"message","content":[{"type":"refusal","refusal":"no"}]}]})).is_err());
    }
}
