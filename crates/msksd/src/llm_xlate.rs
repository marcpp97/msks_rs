//! Translation between the OpenAI chat-completions shape and the Anthropic
//! Messages shape (the original delegated this to LiteLLM). Pure JSON in,
//! JSON out, plus a streaming SSE converter.
//!
//! Covered: text, system prompts, images (data URLs and URLs), tools and
//! tool results, stop sequences, sampling parameters, usage and streaming.
//! Not covered: audio, files, logprobs, `n > 1`, prompt caching controls.

use serde_json::{Map, Value, json};

const DEFAULT_MAX_TOKENS: u64 = 4096;

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn parse_args(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|_| json!({}))
}

fn push_msg(out: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last["role"] == role
        && let Some(c) = last["content"].as_array_mut()
    {
        c.extend(blocks);
        return;
    }
    out.push(json!({"role": role, "content": blocks}));
}

// ---- requests -------------------------------------------------------------

/// An OpenAI `chat/completions` body as an Anthropic `messages` body.
pub fn openai_to_anthropic_req(v: &Value, model: &str) -> Value {
    let mut system: Vec<String> = Vec::new();
    let mut msgs: Vec<Value> = Vec::new();
    for m in v["messages"].as_array().into_iter().flatten() {
        let role = m["role"].as_str().unwrap_or("user");
        match role {
            "system" | "developer" => system.push(text_of(&m["content"])),
            "tool" => push_msg(
                &mut msgs,
                "user",
                vec![json!({
                    "type": "tool_result",
                    "tool_use_id": m["tool_call_id"],
                    "content": text_of(&m["content"]),
                })],
            ),
            "assistant" => {
                let mut blocks = Vec::new();
                let t = text_of(&m["content"]);
                if !t.is_empty() {
                    blocks.push(json!({"type": "text", "text": t}));
                }
                for c in m["tool_calls"].as_array().into_iter().flatten() {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": c["id"],
                        "name": c["function"]["name"],
                        "input": parse_args(c["function"]["arguments"].as_str().unwrap_or("{}")),
                    }));
                }
                push_msg(&mut msgs, "assistant", blocks);
            }
            _ => {
                let blocks = match &m["content"] {
                    Value::String(s) => vec![json!({"type": "text", "text": s})],
                    Value::Array(a) => a.iter().filter_map(part_to_block).collect(),
                    _ => Vec::new(),
                };
                push_msg(&mut msgs, "user", blocks);
            }
        }
    }
    let mut o = Map::new();
    o.insert("model".into(), model.into());
    o.insert("messages".into(), Value::Array(msgs));
    let max = v["max_tokens"]
        .as_u64()
        .or_else(|| v["max_completion_tokens"].as_u64())
        .unwrap_or(DEFAULT_MAX_TOKENS);
    o.insert("max_tokens".into(), max.into());
    if !system.is_empty() {
        o.insert("system".into(), system.join("\n\n").into());
    }
    for k in ["temperature", "top_p", "stream"] {
        if !v[k].is_null() {
            o.insert(k.into(), v[k].clone());
        }
    }
    match &v["stop"] {
        Value::String(s) => {
            o.insert("stop_sequences".into(), json!([s]));
        }
        Value::Array(a) if !a.is_empty() => {
            o.insert("stop_sequences".into(), Value::Array(a.clone()));
        }
        _ => {}
    }
    if let Some(t) = v["tools"].as_array() {
        let tools: Vec<Value> = t
            .iter()
            .filter(|t| t["type"] == "function")
            .map(|t| {
                json!({
                    "name": t["function"]["name"],
                    "description": t["function"]["description"],
                    "input_schema": if t["function"]["parameters"].is_null()
                        { json!({"type": "object", "properties": {}}) }
                        else { t["function"]["parameters"].clone() },
                })
            })
            .collect();
        if !tools.is_empty() {
            o.insert("tools".into(), Value::Array(tools));
        }
    }
    match &v["tool_choice"] {
        Value::String(s) if s == "auto" => {
            o.insert("tool_choice".into(), json!({"type": "auto"}));
        }
        Value::String(s) if s == "required" => {
            o.insert("tool_choice".into(), json!({"type": "any"}));
        }
        Value::String(s) if s == "none" => {
            o.insert("tool_choice".into(), json!({"type": "none"}));
        }
        Value::Object(c) if c.contains_key("function") => {
            o.insert(
                "tool_choice".into(),
                json!({"type": "tool", "name": c["function"]["name"]}),
            );
        }
        _ => {}
    }
    Value::Object(o)
}

fn part_to_block(p: &Value) -> Option<Value> {
    match p["type"].as_str()? {
        "text" => Some(json!({"type": "text", "text": p["text"]})),
        "image_url" => {
            let url = p["image_url"]["url"]
                .as_str()
                .or_else(|| p["image_url"].as_str())?;
            if let Some(rest) = url.strip_prefix("data:") {
                let (meta, data) = rest.split_once(',')?;
                let media = meta.split(';').next().unwrap_or("image/png");
                Some(json!({"type": "image",
                    "source": {"type": "base64", "media_type": media, "data": data}}))
            } else {
                Some(json!({"type": "image", "source": {"type": "url", "url": url}}))
            }
        }
        _ => None,
    }
}

/// An Anthropic `messages` body as an OpenAI `chat/completions` body.
pub fn anthropic_to_openai_req(v: &Value, model: &str) -> Value {
    let mut msgs: Vec<Value> = Vec::new();
    let sys = text_of(&v["system"]);
    if !sys.is_empty() {
        msgs.push(json!({"role": "system", "content": sys}));
    }
    for m in v["messages"].as_array().into_iter().flatten() {
        let role = m["role"].as_str().unwrap_or("user");
        let blocks: Vec<Value> = match &m["content"] {
            Value::String(s) => vec![json!({"type": "text", "text": s})],
            Value::Array(a) => a.clone(),
            _ => Vec::new(),
        };
        if role == "assistant" {
            let text = text_of(&Value::Array(
                blocks
                    .iter()
                    .filter(|b| b["type"] == "text")
                    .cloned()
                    .collect(),
            ));
            let calls: Vec<Value> = blocks
                .iter()
                .filter(|b| b["type"] == "tool_use")
                .map(|b| {
                    json!({"id": b["id"], "type": "function", "function": {
                        "name": b["name"], "arguments": b["input"].to_string()}})
                })
                .collect();
            let mut o = json!({"role": "assistant",
                "content": if text.is_empty() { Value::Null } else { text.into() }});
            if !calls.is_empty() {
                o["tool_calls"] = Value::Array(calls);
            }
            msgs.push(o);
        } else {
            // Tool results first (OpenAI wants them right after the call).
            let mut parts = Vec::new();
            for b in &blocks {
                match b["type"].as_str().unwrap_or("") {
                    "tool_result" => msgs.push(json!({
                        "role": "tool",
                        "tool_call_id": b["tool_use_id"],
                        "content": text_of(&b["content"]),
                    })),
                    "text" => parts.push(json!({"type": "text", "text": b["text"]})),
                    "image" => {
                        let s = &b["source"];
                        let url = if s["type"] == "base64" {
                            format!(
                                "data:{};base64,{}",
                                s["media_type"].as_str().unwrap_or("image/png"),
                                s["data"].as_str().unwrap_or("")
                            )
                        } else {
                            s["url"].as_str().unwrap_or("").to_string()
                        };
                        parts.push(json!({"type": "image_url", "image_url": {"url": url}}));
                    }
                    _ => {}
                }
            }
            if parts.len() == 1 && parts[0]["type"] == "text" {
                msgs.push(json!({"role": "user", "content": parts[0]["text"]}));
            } else if !parts.is_empty() {
                msgs.push(json!({"role": "user", "content": parts}));
            }
        }
    }
    let mut o = Map::new();
    o.insert("model".into(), model.into());
    o.insert("messages".into(), Value::Array(msgs));
    for k in ["max_tokens", "temperature", "top_p"] {
        if !v[k].is_null() {
            o.insert(k.into(), v[k].clone());
        }
    }
    if let Some(s) = v["stop_sequences"].as_array()
        && !s.is_empty()
    {
        o.insert("stop".into(), Value::Array(s.clone()));
    }
    if v["stream"] == true {
        o.insert("stream".into(), true.into());
        o.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if let Some(t) = v["tools"].as_array() {
        let tools: Vec<Value> = t
            .iter()
            .map(|t| {
                json!({"type": "function", "function": {
                    "name": t["name"], "description": t["description"],
                    "parameters": t["input_schema"]}})
            })
            .collect();
        if !tools.is_empty() {
            o.insert("tools".into(), Value::Array(tools));
        }
    }
    match v["tool_choice"]["type"].as_str() {
        Some("auto") => {
            o.insert("tool_choice".into(), "auto".into());
        }
        Some("any") => {
            o.insert("tool_choice".into(), "required".into());
        }
        Some("none") => {
            o.insert("tool_choice".into(), "none".into());
        }
        Some("tool") => {
            o.insert(
                "tool_choice".into(),
                json!({"type": "function", "function": {"name": v["tool_choice"]["name"]}}),
            );
        }
        _ => {}
    }
    Value::Object(o)
}

// ---- responses ------------------------------------------------------------

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn finish_of_stop(r: &str) -> &'static str {
    match r {
        "max_tokens" => "length",
        "tool_use" => "tool_calls",
        _ => "stop",
    }
}

fn stop_of_finish(r: &str) -> &'static str {
    match r {
        "length" => "max_tokens",
        "tool_calls" | "function_call" => "tool_use",
        _ => "end_turn",
    }
}

/// An Anthropic message as an OpenAI chat completion.
pub fn anthropic_resp_to_openai(v: &Value, asked: &str) -> Value {
    let mut text = String::new();
    let mut calls = Vec::new();
    for b in v["content"].as_array().into_iter().flatten() {
        match b["type"].as_str().unwrap_or("") {
            "text" => text.push_str(b["text"].as_str().unwrap_or("")),
            "tool_use" => calls.push(json!({"id": b["id"], "type": "function",
                "function": {"name": b["name"], "arguments": b["input"].to_string()}})),
            _ => {}
        }
    }
    let mut msg = json!({"role": "assistant",
        "content": if text.is_empty() && !calls.is_empty() { Value::Null } else { text.into() }});
    if !calls.is_empty() {
        msg["tool_calls"] = Value::Array(calls);
    }
    let (i, o) = (
        v["usage"]["input_tokens"].as_u64().unwrap_or(0),
        v["usage"]["output_tokens"].as_u64().unwrap_or(0),
    );
    json!({
        "id": format!("chatcmpl-{}", v["id"].as_str().unwrap_or("0")),
        "object": "chat.completion",
        "created": now(),
        "model": asked,
        "choices": [{"index": 0, "message": msg,
            "finish_reason": finish_of_stop(v["stop_reason"].as_str().unwrap_or("end_turn"))}],
        "usage": {"prompt_tokens": i, "completion_tokens": o, "total_tokens": i + o},
    })
}

/// An OpenAI chat completion as an Anthropic message.
pub fn openai_resp_to_anthropic(v: &Value, asked: &str) -> Value {
    let ch = &v["choices"][0];
    let mut content = Vec::new();
    if let Some(t) = ch["message"]["content"].as_str()
        && !t.is_empty()
    {
        content.push(json!({"type": "text", "text": t}));
    }
    for c in ch["message"]["tool_calls"].as_array().into_iter().flatten() {
        content.push(
            json!({"type": "tool_use", "id": c["id"], "name": c["function"]["name"],
            "input": parse_args(c["function"]["arguments"].as_str().unwrap_or("{}"))}),
        );
    }
    json!({
        "id": format!("msg_{}", v["id"].as_str().unwrap_or("0")),
        "type": "message",
        "role": "assistant",
        "model": asked,
        "content": content,
        "stop_reason": stop_of_finish(ch["finish_reason"].as_str().unwrap_or("stop")),
        "stop_sequence": Value::Null,
        "usage": {"input_tokens": v["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
            "output_tokens": v["usage"]["completion_tokens"].as_u64().unwrap_or(0)},
    })
}

/// An upstream error body as `(kind, message)`.
pub fn error_of(body: &[u8]) -> (String, String) {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let e = &v["error"];
    let msg = e["message"]
        .as_str()
        .or_else(|| e.as_str())
        .unwrap_or("upstream error")
        .to_string();
    let kind = e["type"].as_str().unwrap_or("api_error").to_string();
    (kind, msg)
}

// ---- streaming ------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
pub enum Dir {
    /// Anthropic events in, OpenAI chunks out.
    AnthropicToOpenAi,
    /// OpenAI chunks in, Anthropic events out.
    OpenAiToAnthropic,
}

/// Incremental SSE converter: feed upstream bytes, get client bytes.
pub struct Sse {
    dir: Dir,
    asked: String,
    buf: String,
    id: String,
    started: bool,
    done: bool,
    // Anthropic -> OpenAI
    tool_idx: std::collections::HashMap<u64, u64>,
    usage_in: u64,
    // OpenAI -> Anthropic
    block: Option<(u64, bool)>, // (index, is_tool)
    next_block: u64,
    last_tool: Option<u64>,
    stop: Option<String>,
    usage_out: u64,
}

fn sse(event: Option<&str>, data: &Value) -> String {
    match event {
        Some(e) => format!("event: {e}\ndata: {data}\n\n"),
        None => format!("data: {data}\n\n"),
    }
}

impl Sse {
    pub fn new(dir: Dir, asked: &str) -> Self {
        Sse {
            dir,
            asked: asked.into(),
            buf: String::new(),
            id: format!("{:x}", now()),
            started: false,
            done: false,
            tool_idx: Default::default(),
            usage_in: 0,
            block: None,
            next_block: 0,
            last_tool: None,
            stop: None,
            usage_out: 0,
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.buf
            .push_str(&String::from_utf8_lossy(bytes).replace("\r\n", "\n"));
        let mut out = String::new();
        while let Some(i) = self.buf.find("\n\n") {
            let ev: String = self.buf.drain(..i + 2).collect();
            let (mut name, mut data) = (None, String::new());
            for l in ev.lines() {
                if let Some(d) = l.strip_prefix("data:") {
                    data.push_str(d.trim_start());
                } else if let Some(e) = l.strip_prefix("event:") {
                    name = Some(e.trim().to_string());
                }
            }
            if data.is_empty() {
                continue;
            }
            match self.dir {
                Dir::AnthropicToOpenAi => out.push_str(&self.a2o(name.as_deref(), &data)),
                Dir::OpenAiToAnthropic => out.push_str(&self.o2a(&data)),
            }
        }
        out.into_bytes()
    }

    /// Closing frames if the upstream ended without its own terminator.
    pub fn finish(&mut self) -> Vec<u8> {
        match self.dir {
            Dir::AnthropicToOpenAi if !self.done => {
                self.done = true;
                b"data: [DONE]\n\n".to_vec()
            }
            Dir::OpenAiToAnthropic => self.o2a_close().into_bytes(),
            _ => Vec::new(),
        }
    }

    fn chunk(&self, delta: Value, finish: Value) -> Value {
        json!({"id": format!("chatcmpl-{}", self.id), "object": "chat.completion.chunk",
            "created": now(), "model": self.asked,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    }

    fn a2o(&mut self, name: Option<&str>, data: &str) -> String {
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return String::new();
        };
        let kind = name.or_else(|| v["type"].as_str()).unwrap_or("");
        match kind {
            "message_start" => {
                self.id = v["message"]["id"].as_str().unwrap_or(&self.id).to_string();
                self.usage_in = v["message"]["usage"]["input_tokens"].as_u64().unwrap_or(0);
                self.started = true;
                sse(
                    None,
                    &self.chunk(json!({"role": "assistant", "content": ""}), Value::Null),
                )
            }
            "content_block_start" => {
                let b = &v["content_block"];
                if b["type"] == "tool_use" {
                    let n = self.tool_idx.len() as u64;
                    self.tool_idx.insert(v["index"].as_u64().unwrap_or(0), n);
                    sse(
                        None,
                        &self.chunk(
                            json!({"tool_calls": [{"index": n, "id": b["id"], "type": "function",
                                "function": {"name": b["name"], "arguments": ""}}]}),
                            Value::Null,
                        ),
                    )
                } else {
                    String::new()
                }
            }
            "content_block_delta" => {
                let d = &v["delta"];
                match d["type"].as_str().unwrap_or("") {
                    "text_delta" => sse(
                        None,
                        &self.chunk(json!({"content": d["text"]}), Value::Null),
                    ),
                    "input_json_delta" => {
                        let n = self
                            .tool_idx
                            .get(&v["index"].as_u64().unwrap_or(0))
                            .copied()
                            .unwrap_or(0);
                        sse(
                            None,
                            &self.chunk(
                                json!({"tool_calls": [{"index": n,
                                    "function": {"arguments": d["partial_json"]}}]}),
                                Value::Null,
                            ),
                        )
                    }
                    _ => String::new(),
                }
            }
            "message_delta" => {
                let fin = finish_of_stop(v["delta"]["stop_reason"].as_str().unwrap_or("end_turn"));
                let o = v["usage"]["output_tokens"].as_u64().unwrap_or(0);
                let mut c = self.chunk(json!({}), fin.into());
                c["usage"] = json!({"prompt_tokens": self.usage_in, "completion_tokens": o,
                    "total_tokens": self.usage_in + o});
                sse(None, &c)
            }
            "message_stop" => {
                self.done = true;
                "data: [DONE]\n\n".into()
            }
            "error" => {
                let (_, m) = error_of(data.as_bytes());
                sse(None, &json!({"error": {"message": m, "type": "api_error"}}))
            }
            _ => String::new(),
        }
    }

    fn close_block(&mut self, out: &mut String) {
        if let Some((i, _)) = self.block.take() {
            out.push_str(&sse(
                Some("content_block_stop"),
                &json!({"type": "content_block_stop", "index": i}),
            ));
        }
    }

    fn o2a(&mut self, data: &str) -> String {
        let mut out = String::new();
        if data.trim() == "[DONE]" {
            return self.o2a_close();
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return out;
        };
        if !self.started {
            self.started = true;
            self.id = v["id"].as_str().unwrap_or(&self.id).to_string();
            out.push_str(&sse(
                Some("message_start"),
                &json!({"type": "message_start", "message": {
                    "id": format!("msg_{}", self.id), "type": "message", "role": "assistant",
                    "model": self.asked, "content": [], "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": {"input_tokens": 0, "output_tokens": 0}}}),
            ));
        }
        if let Some(o) = v["usage"]["completion_tokens"].as_u64() {
            self.usage_out = o;
        }
        let ch = &v["choices"][0];
        if let Some(t) = ch["delta"]["content"].as_str()
            && !t.is_empty()
        {
            if !matches!(self.block, Some((_, false))) {
                self.close_block(&mut out);
                let i = self.next_block;
                self.next_block += 1;
                self.block = Some((i, false));
                out.push_str(&sse(
                    Some("content_block_start"),
                    &json!({"type": "content_block_start", "index": i,
                        "content_block": {"type": "text", "text": ""}}),
                ));
            }
            let i = self.block.map_or(0, |b| b.0);
            out.push_str(&sse(
                Some("content_block_delta"),
                &json!({"type": "content_block_delta", "index": i,
                    "delta": {"type": "text_delta", "text": t}}),
            ));
        }
        for c in ch["delta"]["tool_calls"].as_array().into_iter().flatten() {
            let n = c["index"].as_u64().unwrap_or(0);
            if self.last_tool != Some(n) || !matches!(self.block, Some((_, true))) {
                self.close_block(&mut out);
                let i = self.next_block;
                self.next_block += 1;
                self.block = Some((i, true));
                self.last_tool = Some(n);
                out.push_str(&sse(
                    Some("content_block_start"),
                    &json!({"type": "content_block_start", "index": i,
                        "content_block": {"type": "tool_use", "id": c["id"],
                            "name": c["function"]["name"], "input": {}}}),
                ));
            }
            if let Some(a) = c["function"]["arguments"].as_str()
                && !a.is_empty()
            {
                let i = self.block.map_or(0, |b| b.0);
                out.push_str(&sse(
                    Some("content_block_delta"),
                    &json!({"type": "content_block_delta", "index": i,
                        "delta": {"type": "input_json_delta", "partial_json": a}}),
                ));
            }
        }
        if let Some(f) = ch["finish_reason"].as_str() {
            self.stop = Some(stop_of_finish(f).to_string());
        }
        out
    }

    fn o2a_close(&mut self) -> String {
        if self.done || !self.started {
            return String::new();
        }
        self.done = true;
        let mut out = String::new();
        self.close_block(&mut out);
        out.push_str(&sse(
            Some("message_delta"),
            &json!({"type": "message_delta",
                "delta": {"stop_reason": self.stop.clone().unwrap_or("end_turn".into()),
                    "stop_sequence": Value::Null},
                "usage": {"output_tokens": self.usage_out}}),
        ));
        out.push_str(&sse(Some("message_stop"), &json!({"type": "message_stop"})));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_request_becomes_anthropic() {
        let r = openai_to_anthropic_req(
            &json!({"model": "x", "stop": "END", "temperature": 0.2,
                "messages": [
                    {"role": "system", "content": "be brief"},
                    {"role": "user", "content": [{"type": "text", "text": "hi"},
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}}]},
                    {"role": "assistant", "content": null, "tool_calls": [
                        {"id": "c1", "type": "function",
                         "function": {"name": "f", "arguments": "{\"a\":1}"}}]},
                    {"role": "tool", "tool_call_id": "c1", "content": "42"}],
                "tools": [{"type": "function", "function": {"name": "f",
                    "description": "d", "parameters": {"type": "object"}}}],
                "tool_choice": "required"}),
            "claude-x",
        );
        assert_eq!(r["model"], "claude-x");
        assert_eq!(r["system"], "be brief");
        assert_eq!(r["max_tokens"], 4096);
        assert_eq!(r["stop_sequences"], json!(["END"]));
        assert_eq!(r["messages"][0]["content"][1]["source"]["data"], "AAA");
        assert_eq!(r["messages"][1]["content"][0]["input"], json!({"a": 1}));
        assert_eq!(r["messages"][2]["content"][0]["type"], "tool_result");
        assert_eq!(r["tools"][0]["input_schema"], json!({"type": "object"}));
        assert_eq!(r["tool_choice"], json!({"type": "any"}));
    }

    #[test]
    fn anthropic_request_becomes_openai() {
        let r = anthropic_to_openai_req(
            &json!({"model": "x", "max_tokens": 50, "system": [{"type": "text", "text": "S"}],
                "stream": true, "stop_sequences": ["Z"],
                "messages": [
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": [
                        {"type": "text", "text": "calling"},
                        {"type": "tool_use", "id": "t1", "name": "f", "input": {"a": 1}}]},
                    {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "t1", "content": "ok"},
                        {"type": "text", "text": "thanks"}]}],
                "tools": [{"name": "f", "description": "d", "input_schema": {"type": "object"}}],
                "tool_choice": {"type": "tool", "name": "f"}}),
            "gpt-x",
        );
        assert_eq!(r["messages"][0], json!({"role": "system", "content": "S"}));
        assert_eq!(
            r["messages"][2]["tool_calls"][0]["function"]["arguments"],
            "{\"a\":1}"
        );
        assert_eq!(r["messages"][3]["role"], "tool");
        assert_eq!(
            r["messages"][4],
            json!({"role": "user", "content": "thanks"})
        );
        assert_eq!(r["stop"], json!(["Z"]));
        assert_eq!(r["stream_options"]["include_usage"], true);
        assert_eq!(r["tool_choice"]["function"]["name"], "f");
        assert_eq!(
            r["tools"][0]["function"]["parameters"],
            json!({"type": "object"})
        );
    }

    #[test]
    fn responses_translate_both_ways() {
        let o = anthropic_resp_to_openai(
            &json!({"id": "m1", "stop_reason": "tool_use", "usage": {"input_tokens": 3, "output_tokens": 4},
                "content": [{"type": "text", "text": "x"},
                    {"type": "tool_use", "id": "t", "name": "f", "input": {"k": 1}}]}),
            "alias",
        );
        assert_eq!(o["model"], "alias");
        assert_eq!(o["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(o["usage"]["total_tokens"], 7);
        assert_eq!(
            o["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            "{\"k\":1}"
        );
        let a = openai_resp_to_anthropic(
            &json!({"id": "c9", "usage": {"prompt_tokens": 5, "completion_tokens": 6},
                "choices": [{"finish_reason": "length", "message": {"content": "hey"}}]}),
            "alias",
        );
        assert_eq!(a["stop_reason"], "max_tokens");
        assert_eq!(a["content"][0]["text"], "hey");
        assert_eq!(a["usage"]["output_tokens"], 6);
    }

    #[test]
    fn anthropic_stream_becomes_openai_chunks() {
        let mut s = Sse::new(Dir::AnthropicToOpenAi, "alias");
        let ev = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":2}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        // Split mid-event to exercise buffering.
        let (a, b) = ev.split_at(60);
        let mut out = s.feed(a.as_bytes());
        out.extend(s.feed(b.as_bytes()));
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("\"content\":\"Hel\""), "{out}");
        assert!(out.contains("\"finish_reason\":\"stop\""), "{out}");
        assert!(out.contains("\"completion_tokens\":3"), "{out}");
        assert!(out.ends_with("data: [DONE]\n\n"), "{out}");
    }

    #[test]
    fn openai_stream_becomes_anthropic_events() {
        let mut s = Sse::new(Dir::OpenAiToAnthropic, "alias");
        let ev = "data: {\"id\":\"c\",\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n\
data: {\"id\":\"c\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"t\",\"function\":{\"name\":\"f\",\"arguments\":\"{\\\"a\\\"\"}}]}}]}\n\n\
data: {\"id\":\"c\",\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
data: {\"id\":\"c\",\"choices\":[],\"usage\":{\"completion_tokens\":9}}\n\n\
data: [DONE]\n\n";
        let out = String::from_utf8(s.feed(ev.as_bytes())).unwrap();
        let pos = |p: &str| out.find(p).unwrap_or_else(|| panic!("{p} in {out}"));
        assert!(pos("message_start") < pos("\"text_delta\""));
        assert!(pos("\"text_delta\"") < pos("\"tool_use\""));
        assert!(pos("input_json_delta") < pos("message_delta"));
        assert!(out.contains("\"stop_reason\":\"tool_use\""), "{out}");
        assert!(out.contains("\"output_tokens\":9"), "{out}");
        assert!(
            out.trim_end().ends_with("\"type\":\"message_stop\"}"),
            "{out}"
        );
        assert!(s.finish().is_empty());
    }
}
