//! OpenAI-compatible GenAI client covering OpenAI, Azure OpenAI, Ollama, and llama.cpp.

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64_STD;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Map, Value, json};

use super::{ChatResult, ChatToolCall, EmbedInput, GenAiProviderKind};

const MAX_REPLY: u64 = 64 * 1024 * 1024;

pub(crate) fn data_url(jpeg: &[u8]) -> String {
    format!("data:image/jpeg;base64,{}", B64_STD.encode(jpeg))
}

/// Ollama may skip required fields when a schema carries more than its shape.
fn bare_schema(schema: &Value, names: bool) -> Value {
    const EXTRA: [&str; 4] = ["title", "description", "minimum", "maximum"];
    match schema {
        Value::Object(fields) => fields
            .iter()
            .filter(|(key, _)| names || !EXTRA.contains(&key.as_str()))
            .map(|(key, value)| {
                (
                    key.clone(),
                    bare_schema(value, !names && key == "properties"),
                )
            })
            .collect(),
        Value::Array(items) => items.iter().map(|v| bare_schema(v, false)).collect(),
        other => other.clone(),
    }
}

#[derive(Debug, Clone)]
pub struct OpenAiClient {
    pub kind: GenAiProviderKind,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub api_version: Option<String>,
    pub provider_options: BTreeMap<String, Value>,
    pub runtime_options: BTreeMap<String, Value>,
    pub timeout: Duration,
}

impl OpenAiClient {
    pub fn new(
        kind: GenAiProviderKind,
        base_url: Option<&str>,
        api_key: Option<&str>,
        model: &str,
        provider_options: BTreeMap<String, Value>,
        runtime_options: BTreeMap<String, Value>,
        timeout: Duration,
    ) -> Result<Self, String> {
        let mut api_version = None;
        let raw_base = base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| {
                provider_options
                    .get("base_url")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .unwrap_or_else(|| match kind {
                GenAiProviderKind::OpenAi => "https://api.openai.com/v1".to_string(),
                GenAiProviderKind::Ollama => "http://localhost:11434/v1".to_string(),
                GenAiProviderKind::LlamaCpp => "http://localhost:8080/v1".to_string(),
                _ => String::new(),
            });

        let resolved_base = if kind == GenAiProviderKind::AzureOpenAi {
            let parsed = url::Url::parse(&raw_base)
                .map_err(|e| format!("Invalid Azure OpenAI base_url: {e}"))?;
            api_version = parsed
                .query_pairs()
                .find(|(k, _)| k == "api-version")
                .map(|(_, v)| v.into_owned());
            if api_version.is_none() {
                return Err("Azure OpenAI base_url must include ?api-version=...".to_string());
            }
            let host = parsed
                .host_str()
                .ok_or_else(|| "Azure OpenAI base_url missing host".to_string())?;
            let port_part = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
            format!("{}://{}{}", parsed.scheme(), host, port_part)
        } else {
            let trimmed = raw_base.trim_end_matches('/');
            let local = matches!(
                kind,
                GenAiProviderKind::LlamaCpp | GenAiProviderKind::Ollama
            );
            if local && !trimmed.ends_with("/v1") {
                format!("{trimmed}/v1")
            } else {
                trimmed.to_string()
            }
        };

        let key = api_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| match kind {
                GenAiProviderKind::OpenAi => std::env::var("OPENAI_API_KEY").ok(),
                GenAiProviderKind::AzureOpenAi => std::env::var("AZURE_OPENAI_API_KEY").ok(),
                _ => None,
            })
            .unwrap_or_default();

        Ok(Self {
            kind,
            base_url: resolved_base,
            api_key: key,
            model: model.to_string(),
            api_version,
            provider_options,
            runtime_options,
            timeout,
        })
    }

    fn endpoint(&self, route: &str) -> String {
        if self.kind == GenAiProviderKind::AzureOpenAi {
            let ver = self.api_version.as_deref().unwrap_or("2024-06-01");
            if route == "models" {
                return format!("{}/openai/models?api-version={ver}", self.base_url);
            }
            let dep = utf8_percent_encode(&self.model, NON_ALPHANUMERIC);
            return format!(
                "{}/openai/deployments/{dep}/{route}?api-version={ver}",
                self.base_url
            );
        }
        format!("{}/{route}", self.base_url.trim_end_matches('/'))
    }

    fn agent(&self) -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_global(Some(self.timeout))
            .http_status_as_error(false)
            .build()
            .new_agent()
    }

    pub fn list_models(&self) -> Result<Vec<String>, String> {
        let url = self.endpoint("models");
        let agent = self.agent();
        let mut req = agent.get(&url);
        if !self.api_key.is_empty() {
            if self.kind == GenAiProviderKind::AzureOpenAi {
                req = req.header("api-key", &self.api_key);
            } else {
                req = req.header("Authorization", &format!("Bearer {}", self.api_key));
            }
        }
        let mut resp = req.call().map_err(|e| format!("HTTP error: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| format!("Read error: {e}"))?;
        if !(200..300).contains(&status) {
            return Err(format!("Provider returned HTTP {status}: {text}"));
        }
        let val: Value = serde_json::from_str(&text).map_err(|e| format!("JSON error: {e}"))?;
        let mut models = Vec::new();
        if let Some(arr) = val.get("data").and_then(Value::as_array) {
            for item in arr {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    models.push(id.to_string());
                }
                if let Some(aliases) = item.get("aliases").and_then(Value::as_array) {
                    for a in aliases.iter().filter_map(Value::as_str) {
                        models.push(a.to_string());
                    }
                }
            }
        }
        models.sort();
        models.dedup();
        Ok(models)
    }

    /// The Ollama server itself, whose own API takes options that the
    /// OpenAI-compatible one ignores.
    fn ollama_chat(&self, prompt: &str, images: &[Vec<u8>], extra: Value) -> Result<Value, String> {
        let mut message = json!({ "role": "user", "content": prompt });
        if !images.is_empty() {
            let images: Vec<String> = images.iter().map(|i| B64_STD.encode(i)).collect();
            message["images"] = json!(images);
        }
        let mut body =
            json!({ "model": self.model, "messages": [message], "stream": false, "think": false });
        let defaults =
            json!({ "temperature": 0.5, "repeat_penalty": 1.05, "presence_penalty": 0.3 });
        let mut options = defaults.as_object().cloned().unwrap_or_default();
        for source in [&self.provider_options, &self.runtime_options] {
            for (key, value) in source {
                match key.as_str() {
                    "base_url" | "context_size" => {}
                    "options" => options.extend(value.as_object().cloned().unwrap_or_default()),
                    _ => body[key] = value.clone(),
                }
            }
        }
        for (key, value) in extra.as_object().into_iter().flatten() {
            match key.as_str() {
                "num_predict" => drop(options.insert(key.clone(), value.clone())),
                _ => body[key] = value.clone(),
            }
        }
        body["options"] = Value::Object(options);
        let base = self.base_url.trim_end_matches("/v1");
        let payload = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
        let text = self
            .post(&format!("{base}/api/chat"), "application/json", &payload)
            .map_err(|(_, e)| e)?;
        serde_json::from_str(&text).map_err(|e| format!("JSON parse: {e}"))
    }

    /// What a minimal prompt costs, with or without an image. Only local
    /// servers are asked, as others charge for it.
    pub fn count_tokens(&self, image: Option<&[u8]>) -> Option<u64> {
        let images: Vec<Vec<u8>> = image.into_iter().map(<[u8]>::to_vec).collect();
        match self.kind {
            GenAiProviderKind::Ollama => self
                .ollama_chat(".", &images, json!({ "num_predict": 1 }))
                .ok()?["prompt_eval_count"]
                .as_u64(),
            GenAiProviderKind::LlamaCpp => {
                let mut content = vec![json!({ "type": "text", "text": "." })];
                content.extend(
                    images.iter().map(
                        |i| json!({ "type": "image_url", "image_url": { "url": data_url(i) } }),
                    ),
                );
                let body = json!({
                    "model": self.model,
                    "messages": [{ "role": "user", "content": content }],
                    "max_tokens": 1,
                });
                let body = serde_json::to_vec(&body).ok()?;
                let reply = self
                    .post(
                        &self.endpoint("chat/completions"),
                        "application/json",
                        &body,
                    )
                    .ok()?;
                serde_json::from_str::<Value>(&reply).ok()?["usage"]["prompt_tokens"].as_u64()
            }
            _ => None,
        }
    }

    fn llama_props(&self) -> Option<Value> {
        let base = self.base_url.trim_end_matches("/v1");
        let model = utf8_percent_encode(&self.model, NON_ALPHANUMERIC);
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .new_agent();
        [
            format!("{base}/props?model={model}"),
            format!("{base}/upstream/{model}/props"),
        ]
        .iter()
        .find_map(|url| {
            let mut request = agent.get(url);
            if !self.api_key.is_empty() {
                request = request.header("Authorization", &format!("Bearer {}", self.api_key));
            }
            let text = request.call().ok()?.body_mut().read_to_string().ok()?;
            let props: Value = serde_json::from_str(&text).ok()?;
            props["default_generation_settings"]
                .is_object()
                .then_some(props)
        })
    }

    fn llama_context_size(&self) -> Option<usize> {
        let size = self.llama_props()?["default_generation_settings"]["n_ctx"].as_u64()?;
        usize::try_from(size).ok()
    }

    /// Whether the model takes images, as far as the server tells.
    pub fn supports_vision(&self) -> bool {
        let told = match self.kind {
            GenAiProviderKind::LlamaCpp => self
                .llama_props()
                .and_then(|props| props["modalities"]["vision"].as_bool()),
            GenAiProviderKind::Ollama => self.ollama_capabilities().map(|found| {
                found
                    .iter()
                    .any(|capability| capability.as_str() == Some("vision"))
            }),
            _ => None,
        };
        told.unwrap_or(true)
    }

    fn ollama_capabilities(&self) -> Option<Vec<Value>> {
        let base = self.base_url.trim_end_matches("/v1");
        let body = serde_json::to_vec(&json!({ "model": self.model })).ok()?;
        let reply = self
            .post(&format!("{base}/api/show"), "application/json", &body)
            .ok()?;
        let reply: Value = serde_json::from_str(&reply).ok()?;
        reply["capabilities"].as_array().cloned()
    }

    pub fn context_size(&self) -> usize {
        if let Some(cs) = self
            .provider_options
            .get("context_size")
            .and_then(Value::as_u64)
        {
            return cs as usize;
        }
        if self.kind == GenAiProviderKind::Ollama {
            let size = self
                .provider_options
                .get("options")
                .and_then(|o| o["num_ctx"].as_u64());
            return size.unwrap_or(4096) as usize;
        }
        if self.kind == GenAiProviderKind::LlamaCpp {
            return self.llama_context_size().unwrap_or(4096);
        }
        if self.kind == GenAiProviderKind::AzureOpenAi
            || self.model.to_ascii_lowercase().contains("gpt")
        {
            128_000
        } else {
            8_192
        }
    }

    /// The reply, or the HTTP status if there was one and what went wrong.
    fn post(&self, url: &str, content_type: &str, body: &[u8]) -> Result<String, (u16, String)> {
        let mut request = self.agent().post(url).header("Content-Type", content_type);
        if !self.api_key.is_empty() {
            request = if self.kind == GenAiProviderKind::AzureOpenAi {
                request.header("api-key", &self.api_key)
            } else {
                request.header("Authorization", &format!("Bearer {}", self.api_key))
            };
        }
        let mut reply = request
            .send(body)
            .map_err(|e| (0, format!("OpenAI request failed: {e}")))?;
        let status = reply.status().as_u16();
        let text = reply
            .body_mut()
            .with_config()
            .limit(MAX_REPLY)
            .read_to_string()
            .map_err(|e| (status, format!("Read error: {e}")))?;
        if (200..300).contains(&status) {
            Ok(text)
        } else {
            Err((status, format!("OpenAI HTTP {status}: {text}")))
        }
    }

    pub fn embed(&self, inputs: &[EmbedInput]) -> Result<Vec<Vec<f32>>, String> {
        let (url, body, list) = match self.kind {
            GenAiProviderKind::LlamaCpp => {
                let input: Vec<Value> = inputs
                    .iter()
                    .map(|input| match input {
                        EmbedInput::Text(text) => {
                            json!({ "content": [{ "type": "text", "text": text }] })
                        }
                        EmbedInput::Jpeg(image) => json!({ "content": [
                            { "type": "image_url", "image_url": { "url": data_url(image) } },
                            { "type": "text", "text": "\n" },
                        ] }),
                    })
                    .collect();
                let body =
                    json!({ "model": self.model, "input": input, "encoding_format": "float" });
                (self.endpoint("embeddings"), body, "data")
            }
            GenAiProviderKind::Ollama => {
                let input: Vec<Value> = inputs
                    .iter()
                    .map(|input| match input {
                        EmbedInput::Text(text) => json!(text),
                        EmbedInput::Jpeg(image) => json!({ "image": B64_STD.encode(image) }),
                    })
                    .collect();
                let mut body = json!({ "model": self.model, "input": input });
                for key in ["options", "keep_alive"] {
                    if let Some(value) = self.provider_options.get(key) {
                        body[key] = value.clone();
                    }
                }
                let base = self.base_url.trim_end_matches("/v1");
                (format!("{base}/api/embed"), body, "embeddings")
            }
            _ => return Err("This provider does not support embeddings".to_string()),
        };
        let body = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
        let text = self
            .post(&url, "application/json", &body)
            .map_err(|(_, e)| e)?;
        let reply: Value = serde_json::from_str(&text).map_err(|e| format!("JSON parse: {e}"))?;
        reply[list]
            .as_array()
            .ok_or("The embeddings reply had an unexpected format")?
            .iter()
            .map(|item| {
                let vector = item.get("embedding").unwrap_or(item);
                super::embedding(vector).ok_or("The embeddings reply had no vector".to_string())
            })
            .collect()
    }

    pub fn transcribe(&self, wav: &[u8], language: Option<&str>) -> Result<String, String> {
        if self.kind == GenAiProviderKind::Ollama {
            return Err("Ollama does not support transcription".to_string());
        }
        let mut fields = vec![("model", self.model.as_str()), ("response_format", "json")];
        if let Some(language) = language {
            let newer = self
                .model
                .trim()
                .to_lowercase()
                .starts_with("gpt-transcribe");
            fields.push((if newer { "languages[]" } else { "language" }, language));
        }
        let boundary = format!("frigate-{:032x}", rand::random::<u128>());
        let mut body = Vec::with_capacity(wav.len() + 1024);
        for (name, value) in fields {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                    .as_bytes(),
            );
        }
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(wav);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let content_type = format!("multipart/form-data; boundary={boundary}");
        match self.post(&self.endpoint("audio/transcriptions"), &content_type, &body) {
            Ok(text) => {
                let reply = serde_json::from_str::<Value>(&text);
                let spoken = reply
                    .ok()
                    .and_then(|r| r["text"].as_str().map(String::from));
                Ok(spoken.unwrap_or(text).trim().to_string())
            }
            Err((404, _)) if self.kind == GenAiProviderKind::LlamaCpp => {
                let message = json!({ "role": "user", "content": [
                    { "type": "text", "text": super::transcription_prompt(language) },
                    { "type": "input_audio", "input_audio": { "data": B64_STD.encode(wav), "format": "wav" } },
                ] });
                let reply = self.chat_with_tools(&[message], &[], None, None)?;
                Ok(reply.content.unwrap_or_default().trim().to_string())
            }
            Err((_, e)) => Err(e),
        }
    }

    pub fn send_vision(
        &self,
        prompt: &str,
        images_jpeg: &[Vec<u8>],
        captions: &[String],
        response_schema: Option<&Value>,
    ) -> Result<String, String> {
        if self.kind == GenAiProviderKind::Ollama {
            let mut prompt = prompt.to_string();
            for index in 0..images_jpeg.len() {
                if let Some(caption) = captions.get(index) {
                    prompt.push_str(&format!("\n{caption}"));
                }
                prompt.push_str("\n[img]");
            }
            let extra = response_schema
                .map(|schema| json!({ "format": bare_schema(schema, false) }))
                .unwrap_or(json!({}));
            let reply = self.ollama_chat(&prompt, images_jpeg, extra)?;
            return Ok(reply["message"]["content"]
                .as_str()
                .unwrap_or_default()
                .to_string());
        }
        let mut parts = vec![json!({ "type": "text", "text": prompt })];
        for (index, image) in images_jpeg.iter().enumerate() {
            if let Some(caption) = captions.get(index) {
                parts.push(json!({ "type": "text", "text": caption }));
            }
            let mut url = json!({ "url": data_url(image) });
            if matches!(
                self.kind,
                GenAiProviderKind::OpenAi | GenAiProviderKind::AzureOpenAi
            ) {
                url["detail"] = json!("low");
            }
            parts.push(json!({ "type": "image_url", "image_url": url }));
        }
        let messages = vec![json!({ "role": "user", "content": parts })];
        let res = self.chat_with_tools(&messages, &[], None, response_schema)?;
        Ok(res.content.or(res.reasoning).unwrap_or_default())
    }

    pub fn chat_with_tools(
        &self,
        messages: &[Value],
        tools: &[Value],
        tool_choice: Option<&str>,
        response_schema: Option<&Value>,
    ) -> Result<ChatResult, String> {
        let url = self.endpoint("chat/completions");
        let mut body = Map::new();
        body.insert("model".to_string(), json!(self.model));
        body.insert("messages".to_string(), Value::Array(messages.to_vec()));

        if !tools.is_empty() {
            let cleaned_tools: Vec<Value> = tools
                .iter()
                .map(|t| {
                    let mut c = t.clone();
                    if let Some(obj) = c.as_object_mut() {
                        obj.remove("access");
                    }
                    c
                })
                .collect();
            body.insert("tools".to_string(), Value::Array(cleaned_tools));
            body.insert(
                "tool_choice".to_string(),
                json!(tool_choice.unwrap_or("auto")),
            );
        }

        if let Some(schema) = response_schema {
            let mut strict_schema = schema.clone();
            if let Some(sobj) = strict_schema.as_object_mut() {
                sobj.insert("additionalProperties".to_string(), json!(false));
            }
            body.insert(
                "response_format".to_string(),
                json!({
                    "type": "json_schema",
                    "json_schema": {
                        "name": "review_metadata",
                        "strict": true,
                        "schema": strict_schema,
                    }
                }),
            );
        }

        for (k, v) in &self.runtime_options {
            body.insert(k.clone(), v.clone());
        }

        let payload = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
        let text = self
            .post(&url, "application/json", &payload)
            .map_err(|(_, e)| e)?;

        let val: Value = serde_json::from_str(&text).map_err(|e| format!("JSON parse: {e}"))?;
        let choice = val
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .ok_or_else(|| "OpenAI response missing choices".to_string())?;
        let msg = choice.get("message").unwrap_or(&Value::Null);
        let content = msg.get("content").and_then(Value::as_str).map(String::from);
        let reasoning = msg
            .get("reasoning_content")
            .or_else(|| msg.get("reasoning"))
            .and_then(Value::as_str)
            .map(String::from);
        let finish_reason = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .unwrap_or("stop")
            .to_string();

        let mut tool_calls = Vec::new();
        if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                let id = tc
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let func = tc.get("function").unwrap_or(&Value::Null);
                let name = func
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let args = match func.get("arguments") {
                    Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
                    Some(other) => other.clone(),
                    None => json!({}),
                };
                tool_calls.push(ChatToolCall {
                    id,
                    name,
                    arguments: args,
                    thought_signature: None,
                });
            }
        }

        Ok(ChatResult {
            content,
            reasoning,
            tool_calls,
            finish_reason,
        })
    }
}
