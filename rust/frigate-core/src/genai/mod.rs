mod annotations;
pub mod descriptions;
pub mod gemini;
pub mod monitor;
pub mod openai;
mod prompts;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use frigate_config::types::GenAiProviderConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use gemini::GeminiClient;
use openai::OpenAiClient;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenAiProviderKind {
    OpenAi,
    AzureOpenAi,
    Ollama,
    LlamaCpp,
    Gemini,
}

impl GenAiProviderKind {
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "openai" => Some(Self::OpenAi),
            "azure_openai" | "azure-openai" => Some(Self::AzureOpenAi),
            "ollama" => Some(Self::Ollama),
            "llamacpp" | "llama_cpp" | "llama-cpp" => Some(Self::LlamaCpp),
            "gemini" => Some(Self::Gemini),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatResult {
    pub content: Option<String>,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<ChatToolCall>,
    pub finish_reason: String,
}

pub enum EmbedInput {
    Text(String),
    Jpeg(Vec<u8>),
}

/// Semantic search stores vectors of this length.
const EMBEDDING_LENGTH: usize = 768;

fn embedding(vector: &Value) -> Option<Vec<f32>> {
    fn flatten(value: &Value, out: &mut Vec<f32>) {
        match value {
            Value::Array(items) => items.iter().for_each(|v| flatten(v, out)),
            other => out.extend(other.as_f64().map(|v| v as f32)),
        }
    }
    let mut out = Vec::new();
    flatten(vector, &mut out);
    if out.is_empty() {
        return None;
    }
    out.resize(EMBEDDING_LENGTH, 0.0);
    Some(out)
}

fn transcription_prompt(language: Option<&str>) -> String {
    let mut prompt = "Transcribe the speech in this audio verbatim. Respond with the transcript only, and with nothing at all if there is no speech.".to_string();
    if let Some(language) = language {
        prompt.push_str(&format!(" The speech is in language '{language}'."));
    }
    prompt
}

#[derive(Debug, Clone)]
pub enum ProviderClient {
    OpenAi(OpenAiClient),
    Gemini(GeminiClient),
}

impl ProviderClient {
    pub fn from_config(cfg: &GenAiProviderConfig, timeout: Duration) -> Result<Self, String> {
        let kind = GenAiProviderKind::parse(&cfg.provider)
            .ok_or_else(|| format!("Unknown provider '{}'", cfg.provider))?;
        match kind {
            GenAiProviderKind::Gemini => Ok(Self::Gemini(GeminiClient::new(
                cfg.base_url.as_deref(),
                cfg.api_key.as_deref(),
                &cfg.model,
                cfg.provider_options.clone(),
                cfg.runtime_options.clone(),
                timeout,
            ))),
            other => Ok(Self::OpenAi(OpenAiClient::new(
                other,
                cfg.base_url.as_deref(),
                cfg.api_key.as_deref(),
                &cfg.model,
                cfg.provider_options.clone(),
                cfg.runtime_options.clone(),
                timeout,
            )?)),
        }
    }

    pub fn list_models(&self) -> Result<Vec<String>, String> {
        match self {
            Self::OpenAi(c) => c.list_models(),
            Self::Gemini(c) => c.list_models(),
        }
    }

    pub fn context_size(&self) -> usize {
        match self {
            Self::OpenAi(c) => c.context_size(),
            Self::Gemini(_) => 1_000_000,
        }
    }

    pub fn send_vision(
        &self,
        prompt: &str,
        images_jpeg: &[Vec<u8>],
        captions: &[String],
        response_schema: Option<&Value>,
    ) -> Result<String, String> {
        match self {
            Self::OpenAi(c) => c.send_vision(prompt, images_jpeg, captions, response_schema),
            Self::Gemini(c) => c.send_vision(prompt, images_jpeg, captions, response_schema),
        }
    }

    /// How many tokens an image of this size costs. Local servers and Gemini are
    /// asked once per size, as models differ widely.
    pub fn image_tokens(&self, width: u32, height: u32) -> f64 {
        static KNOWN: Mutex<BTreeMap<String, f64>> = Mutex::new(BTreeMap::new());
        let model = match self {
            Self::OpenAi(c) => format!("{} {}", c.base_url, c.model),
            Self::Gemini(c) => c.model.clone(),
        };
        let key = format!("{model} {width}x{height}");
        if let Some(tokens) = KNOWN.lock().unwrap().get(&key) {
            return *tokens;
        }
        let count = |image: Option<&[u8]>| match self {
            Self::OpenAi(c) => c.count_tokens(image),
            Self::Gemini(c) => c.count_tokens(image),
        };
        let gray = image::RgbImage::from_pixel(width, height, image::Rgb([128; 3]));
        let measured = crate::images::jpeg(&gray.into(), 60).and_then(|jpeg| {
            let without = count(None)?;
            Some(count(Some(&jpeg))?.saturating_sub(without).max(1) as f64)
        });
        match measured {
            Some(tokens) => {
                KNOWN.lock().unwrap().insert(key, tokens);
                tokens
            }
            None => f64::from(width * height) / 1250.0,
        }
    }

    pub fn embed(&self, inputs: &[EmbedInput]) -> Result<Vec<Vec<f32>>, String> {
        match self {
            Self::OpenAi(c) => c.embed(inputs),
            Self::Gemini(c) => c.embed(inputs),
        }
    }

    pub fn transcribe(&self, wav: &[u8], language: Option<&str>) -> Result<String, String> {
        let language = language.filter(|l| !l.is_empty() && *l != "auto");
        match self {
            Self::OpenAi(c) => c.transcribe(wav, language),
            Self::Gemini(c) => c.transcribe(wav, language),
        }
    }

    pub fn chat_with_tools(
        &self,
        messages: &[Value],
        tools: &[Value],
        tool_choice: Option<&str>,
    ) -> Result<ChatResult, String> {
        match self {
            Self::OpenAi(c) => c.chat_with_tools(messages, tools, tool_choice, None),
            Self::Gemini(c) => c.chat_with_tools(messages, tools, tool_choice),
        }
    }
}

/// Manages configured GenAI provider clients across roles (`chat`, `descriptions`,
/// `embeddings`, `transcribe`) and the active VLM monitor job.
pub struct GenAiManager {
    providers: RwLock<BTreeMap<String, GenAiProviderConfig>>,
    pub monitor: monitor::Monitor,
}

impl GenAiManager {
    pub fn new(providers: BTreeMap<String, GenAiProviderConfig>) -> Arc<Self> {
        Arc::new(Self {
            providers: RwLock::new(providers),
            monitor: Default::default(),
        })
    }

    pub fn update_providers(&self, providers: BTreeMap<String, GenAiProviderConfig>) {
        if let Ok(mut guard) = self.providers.write() {
            *guard = providers;
        }
    }

    pub fn saved_api_key(&self, name: &str) -> Option<String> {
        self.providers
            .read()
            .ok()
            .and_then(|g| g.get(name).and_then(|p| p.api_key.clone()))
    }

    pub fn has_role(&self, role: &str) -> bool {
        let providers = self.providers.read().unwrap();
        providers
            .values()
            .any(|p| p.roles.iter().any(|r| r == role))
    }

    pub fn client_for_role(
        &self,
        role: &str,
    ) -> Option<(String, GenAiProviderConfig, ProviderClient)> {
        let guard = self.providers.read().ok()?;
        for (name, cfg) in guard.iter() {
            if cfg.roles.iter().any(|r| r == role)
                && let Ok(client) = ProviderClient::from_config(cfg, Duration::from_secs(60))
            {
                return Some((name.clone(), cfg.clone(), client));
            }
        }
        None
    }

    pub fn list_models(&self) -> Value {
        let snapshot = self.providers.read().map(|g| g.clone()).unwrap_or_default();
        let mut out = Map::new();
        for (name, cfg) in snapshot {
            let models = ProviderClient::from_config(&cfg, Duration::from_secs(10))
                .and_then(|c| c.list_models())
                .unwrap_or_default();
            out.insert(name, json!(models));
        }
        Value::Object(out)
    }

    pub fn role_info(&self) -> Value {
        let mut out = Map::new();
        for role in ["descriptions", "chat", "embeddings", "transcribe"] {
            if let Some((name, cfg, client)) = self.client_for_role(role) {
                out.insert(
                    role.to_string(),
                    json!({
                        "provider": cfg.provider,
                        "name": name,
                        "model": cfg.model,
                        "context_size": client.context_size(),
                    }),
                );
            }
        }
        Value::Object(out)
    }

    pub fn probe(&self, cfg: &GenAiProviderConfig) -> Result<Vec<String>, String> {
        let client = ProviderClient::from_config(cfg, Duration::from_secs(10))?;
        client.list_models()
    }
}

/// Built-in OpenAI-compatible tool definitions exposed by `GET /chat/tools`
/// and used by `POST /chat/completion`.
pub fn default_chat_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "access": "read",
            "function": {
                "name": "search_objects",
                "description": "Search tracked objects in the Frigate database by camera, label, sub_label, zone, or time range.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "cameras": { "type": "array", "items": { "type": "string" } },
                        "labels": { "type": "array", "items": { "type": "string" } },
                        "sub_labels": { "type": "array", "items": { "type": "string" } },
                        "after": { "type": "number" },
                        "before": { "type": "number" },
                        "limit": { "type": "integer", "default": 20 }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "access": "read",
            "function": {
                "name": "get_categorized_object_names",
                "description": "List known face names, recognized license plates, and custom classification labels.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "object_type": { "type": "string" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "access": "read",
            "function": {
                "name": "find_similar_objects",
                "description": "Find visually or semantically similar tracked objects using Frigate embeddings.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "event_id": { "type": "string" },
                        "limit": { "type": "integer", "default": 10 }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "access": "write",
            "function": {
                "name": "set_camera_state",
                "description": "Toggle a camera feature such as detect, motion, recordings, snapshots, or notifications.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "camera": { "type": "string" },
                        "feature": { "type": "string" },
                        "state": { "type": "string", "enum": ["ON", "OFF"] }
                    },
                    "required": ["camera", "feature", "state"]
                }
            }
        }),
        json!({
            "type": "function",
            "access": "write",
            "function": {
                "name": "start_camera_watch",
                "description": "Start a continuous watch job that monitors a camera and notifies the user when a condition is met, e.g. 'tell me when guests arrive'. Only one watch job can run at a time. Returns a job ID.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "camera": { "type": "string", "description": "Camera ID to monitor." },
                        "condition": { "type": "string", "description": "Natural-language description of the condition to watch for." },
                        "max_duration_minutes": { "type": "integer", "description": "Maximum time to watch before giving up (minutes, default 60)." },
                        "labels": { "type": "array", "items": { "type": "string" }, "description": "Object labels that should trigger a check. If omitted, any detection does." },
                        "zones": { "type": "array", "items": { "type": "string" }, "description": "Zone names to filter by." }
                    },
                    "required": ["camera", "condition"]
                }
            }
        }),
        json!({
            "type": "function",
            "access": "write",
            "function": {
                "name": "stop_camera_watch",
                "description": "Cancel the currently running watch job.",
                "parameters": { "type": "object", "properties": {}, "required": [] }
            }
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_kind_parsing_and_azure_url_validation() {
        assert_eq!(
            GenAiProviderKind::parse("azure_openai"),
            Some(GenAiProviderKind::AzureOpenAi)
        );
        assert_eq!(
            GenAiProviderKind::parse("gemini"),
            Some(GenAiProviderKind::Gemini)
        );
        let err = OpenAiClient::new(
            GenAiProviderKind::AzureOpenAi,
            Some("https://example.openai.azure.com/"),
            Some("k"),
            "gpt-4o",
            BTreeMap::new(),
            BTreeMap::new(),
            Duration::from_secs(5),
        );
        assert!(err.is_err());

        let ok = OpenAiClient::new(
            GenAiProviderKind::AzureOpenAi,
            Some("https://example.openai.azure.com/?api-version=2024-06-01"),
            Some("k"),
            "gpt-4o",
            BTreeMap::new(),
            BTreeMap::new(),
            Duration::from_secs(5),
        );
        assert!(ok.is_ok());
    }
}
