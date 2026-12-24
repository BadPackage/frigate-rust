//! What the chat model is told: the tools it can call and the system prompt.

use frigate_config::types::FrigateConfig;
use serde_json::{Value, json};

use super::annotations::title_case;

pub struct AttributeModel {
    pub name: String,
    pub objects: Vec<String>,
}

/// Custom classification models that tag objects with an attribute.
pub fn attribute_models(config: &FrigateConfig) -> Vec<AttributeModel> {
    let custom = &config.classification.custom;
    custom
        .iter()
        .filter(|(_, model)| {
            model["enabled"] != false
                && model["object_config"]["classification_type"] == "attribute"
        })
        .map(|(key, model)| AttributeModel {
            name: model["name"].as_str().unwrap_or(key).to_string(),
            objects: strings(&model["object_config"]["objects"]),
        })
        .collect()
}

pub fn strings(value: &Value) -> Vec<String> {
    match value {
        Value::String(one) if !one.trim().is_empty() => vec![one.trim().to_string()],
        Value::Array(items) => items
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        _ => Vec::new(),
    }
}

fn tool(access: &str, name: &str, description: &str, required: &[&str], fields: Value) -> Value {
    json!({
        "type": "function",
        "access": access,
        "function": {
            "name": name,
            "description": description,
            "parameters": { "type": "object", "properties": fields, "required": required },
        },
    })
}

fn text(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn list(description: &str) -> Value {
    json!({ "type": "array", "items": { "type": "string" }, "description": description })
}

const AFTER: &str = "Start time in ISO 8601 format (e.g., '2024-01-01T00:00:00Z').";
const BEFORE: &str = "End time in ISO 8601 format (e.g., '2024-01-01T23:59:59Z').";

pub fn tool_definitions(config: &FrigateConfig) -> Vec<Value> {
    let semantic = &config.semantic_search;
    let mut search = json!({
        "camera": text("Camera name to filter by (optional)."),
        "label": text("Tracked object class to filter by."),
        "sub_label": text("Name recognized in the detection: a person, delivery company, animal species or breed, or license plate."),
        "after": text(AFTER),
        "before": text(BEFORE),
        "zones": list("List of zone names to filter by."),
        "limit": { "type": "integer", "description": "Maximum number of objects to return (default: 25).", "default": 25 },
    });
    if !attribute_models(config).is_empty() {
        search["attribute"] =
            text("Attribute label produced by a configured classification model (case-sensitive).");
    }
    if semantic.enabled {
        let english = matches!(semantic.model.as_deref(), None | Some("jinav1"));
        let language = if english {
            " The configured embeddings model only understands English, so always write this in English, translating the user's description if they phrased it in another language."
        } else {
            ""
        };
        search["semantic_query"] = text(&format!(
            "Description of an appearance or activity, used to semantically narrow results.{language}"
        ));
    }

    vec![
        tool(
            "read",
            "search_objects",
            "Search the historical record of tracked detections. Use this ONLY for questions about the PAST, e.g. 'did anyone come by today?', 'when was the last car?'. For alerting on future events use start_camera_watch instead.",
            &[],
            search,
        ),
        tool(
            "read",
            "get_categorized_object_names",
            "Every name that can be attached as a sub_label, grouped by object type: recognized faces, named license plates, classification categories, and delivery logos. Takes no arguments and always returns the complete map.",
            &[],
            json!({}),
        ),
        tool(
            "read",
            "find_similar_objects",
            "Find tracked objects visually and semantically similar to a specific past event. Requires semantic search to be enabled.",
            &["event_id"],
            json!({
                "event_id": text("The id of the anchor event to find similar objects to."),
                "after": text(AFTER),
                "before": text(BEFORE),
                "cameras": list("Optional list of cameras to restrict to. Defaults to all."),
                "labels": list("Optional list of labels to restrict to. Defaults to the anchor event's label."),
                "sub_labels": list("Optional list of sub_labels (names) to restrict to."),
                "zones": list("Optional list of zones. An event matches if any of its zones overlap."),
                "similarity_mode": {
                    "type": "string",
                    "enum": ["visual", "semantic", "fused"],
                    "description": "Which similarity signal(s) to use. 'fused' (default) combines visual and semantic.",
                    "default": "fused",
                },
                "min_score": { "type": "number", "description": "Drop matches with a similarity score below this threshold (0.0-1.0)." },
                "limit": { "type": "integer", "description": "Maximum number of matches to return (default: 10).", "default": 10 },
            }),
        ),
        tool(
            "write",
            "set_camera_state",
            "Change a camera's feature state, e.g. turn detection on or off. Only call this when the user explicitly asks to change a setting. Requires admin privileges.",
            &["camera", "feature", "value"],
            json!({
                "camera": text("Camera name to target, or '*' to target all cameras."),
                "feature": {
                    "type": "string",
                    "enum": [
                        "detect", "record", "snapshots", "audio", "motion", "enabled", "birdseye",
                        "birdseye_modes", "improve_contrast", "ptz_autotracker",
                        "motion_contour_area", "motion_threshold", "notifications",
                        "audio_transcription", "review_alerts", "review_detections",
                        "object_descriptions", "review_descriptions", "profile",
                    ],
                    "description": "The feature to change. Most features accept ON or OFF. birdseye_modes accepts CONTINUOUS, MOTION, ALL_OBJECTS, ALERTS, DETECTIONS, NONE, or a comma-separated combination. motion_contour_area and motion_threshold accept a number. profile accepts a profile name or 'none' to deactivate (requires camera='*').",
                },
                "value": text("The value to set, as accepted by the chosen feature."),
            }),
        ),
        tool(
            "read",
            "get_live_context",
            "Current live image and detections (tracked objects, zones, timestamps) for one camera. Use this for questions about what is happening right now. Call it again for each additional camera.",
            &["camera"],
            json!({
                "camera": text("Exact name of a single camera. Wildcards (e.g. '*', 'all') and empty strings are not accepted."),
            }),
        ),
        tool(
            "write",
            "start_camera_watch",
            "Start a continuous watch job that monitors a camera and notifies the user when a condition is met, e.g. 'tell me when guests arrive'. Only one watch job can run at a time. Returns a job ID.",
            &["camera", "condition"],
            json!({
                "camera": text("Camera ID to monitor."),
                "condition": text("Natural-language description of the condition to watch for, e.g. 'a person arrives at the front door'."),
                "max_duration_minutes": { "type": "integer", "description": "Maximum time to watch before giving up (minutes, default 60).", "default": 60 },
                "labels": list("Object labels that should trigger a check (e.g. ['person', 'car']). If omitted, any detection on the camera triggers a check."),
                "zones": list("Zone names to filter by. If specified, only detections in these zones trigger a check."),
            }),
        ),
        tool(
            "write",
            "stop_camera_watch",
            "Cancel the currently running watch job.",
            &[],
            json!({}),
        ),
        tool(
            "read",
            "get_profile_status",
            "Get the active profile and when each profile was last activated. Call this before get_recap to derive the time window for requests like 'what happened while I was away?'.",
            &[],
            json!({}),
        ),
        tool(
            "read",
            "get_recap",
            "Get all activity (alerts and detections) for a time period, as a chronological list with camera, objects, zones, and descriptions when available. Summarize the results for the user.",
            &["after", "before"],
            json!({
                "after": text("Start of the time period in ISO 8601 format (e.g. '2025-03-15T08:00:00')."),
                "before": text("End of the time period in ISO 8601 format (e.g. '2025-03-15T17:00:00')."),
                "cameras": text("Comma-separated camera IDs to include, or 'all' for all cameras. Default is 'all'."),
                "severity": {
                    "type": "string",
                    "enum": ["alert", "detection"],
                    "description": "Filter by severity level. Omit to include both alerts and detections.",
                },
            }),
        ),
        tool(
            "read",
            "get_export_cases",
            "List the export cases (named groups of exported clips) with their IDs, descriptions, and how many exports each holds. Call this before create_export when the user wants a clip added to an existing case.",
            &[],
            json!({}),
        ),
        tool(
            "write",
            "create_export",
            "Export a camera's recording for a time range to a downloadable file, optionally attached to an existing export case. Only call this when the user explicitly asks to export or save a clip.",
            &["camera", "start_time", "end_time"],
            json!({
                "camera": text("Camera ID to export from."),
                "start_time": text("Start of the clip in ISO 8601 format (e.g. '2025-03-15T08:00:00')."),
                "end_time": text("End of the clip in ISO 8601 format (e.g. '2025-03-15T08:05:00')."),
                "name": text("Friendly name for the export (optional)."),
                "source": {
                    "type": "string",
                    "enum": ["recordings", "preview"],
                    "description": "'recordings' (default) exports full-quality footage; 'preview' builds a low-resolution timelapse.",
                    "default": "recordings",
                },
                "export_case_id": text("ID of an existing export case to attach the export to. Use get_export_cases to find it."),
            }),
        ),
        tool(
            "read",
            "get_event_image",
            "View the thumbnail or snapshot image of a specific tracked object so you can describe what it shows. Use the event id from search_objects, find_similar_objects, or an attached event.",
            &["event_id"],
            json!({
                "event_id": text("ID of the tracked object to view."),
                "image": {
                    "type": "string",
                    "enum": ["thumbnail", "snapshot"],
                    "description": "'thumbnail' (default) is a small crop of the object; 'snapshot' is the full camera frame.",
                    "default": "thumbnail",
                },
            }),
        ),
    ]
}

pub fn system_prompt(config: &FrigateConfig) -> String {
    let now = jiff::ZonedDateTime::now();
    let date = now.strftime("%Y-%m-%d");
    let time = now.strftime("%I:%M:%S %p");

    let mut routing = "\n\nWhen routing a search_objects call, pick filters by the shape of the user's request:\n\
        - Generic class ('show me all cars today'): set `label` only.\n\
        - Specific named entity, such as a known person ('John'), delivery company ('Amazon'), animal species/breed ('blue jay', 'golden retriever'), or license plate: set `sub_label` only and leave `label` unset. Call get_categorized_object_names first and use the exact spelling it returns; a guessed spelling matches nothing. If the name is absent, say it is not configured rather than searching for it."
        .to_string();
    if config.semantic_search.enabled {
        routing.push_str("\n- Physical characteristic, appearance, or activity that is NOT a discrete name ('riding a lawn mower', 'someone in a red jacket'): set `semantic_query` with the descriptive phrase, optionally combined with `label`. Never put descriptive phrases in `sub_label`.");
    }

    let mut attributes = String::new();
    let models = attribute_models(config);
    if !models.is_empty() {
        attributes.push_str("\n\nConfigured attribute classification models:\n");
        for model in models {
            let objects = if model.objects.is_empty() {
                "any object".to_string()
            } else {
                model.objects.join(", ")
            };
            attributes.push_str(&format!("- {}: applies to {objects}\n", model.name));
        }
        attributes.push_str("When the user's request matches one of these classifications, set the search_objects `attribute` field to the matching label (case-sensitive) rather than using `semantic_query`. Reserve `semantic_query` for descriptive phrases outside the configured attribute labels.");
    }

    let mut cameras = String::new();
    let mut has_speed = false;
    for (id, camera) in &config.cameras {
        let name = camera.friendly_name.clone();
        let name = name.unwrap_or_else(|| title_case(id));
        let zones: Vec<String> = camera
            .zones
            .iter()
            .map(|(id, zone)| {
                has_speed |= zone
                    .extra
                    .get("distances")
                    .is_some_and(|d| !d.is_null() && d != &json!([]) && d != "");
                let name = zone.friendly_name.clone();
                format!("{} (ID: {id})", name.unwrap_or_else(|| title_case(id)))
            })
            .collect();
        let zones = if zones.is_empty() {
            String::new()
        } else {
            format!(", zones: {}", zones.join(", "))
        };
        cameras.push_str(&format!("\n  - {name} (ID: {id}{zones})"));
    }
    if !cameras.is_empty() {
        cameras = format!(
            "\n\nAvailable cameras:{cameras}\n\nWhen users refer to cameras or zones by their friendly name (e.g., 'Back Deck Camera', 'Front Walkway'), use the corresponding ID (e.g., 'back_deck_cam', 'front_walk') in tool calls. Tool results also identify zones by their ID, so when presenting cameras or zones back to the user, translate the ID to its friendly name."
        );
    }
    let speed = match (has_speed, config.ui.unit_system.as_deref()) {
        (false, _) => "",
        (true, Some("imperial")) => "\n\nReport object speeds to the user in mph.",
        (true, _) => "\n\nReport object speeds to the user in km/h.",
    };

    format!(
        r#"You are a helpful assistant for Frigate, a security camera NVR system. You help users answer questions about their cameras, detected objects, and events.

Current server local date and time: {date} at {time}

Do not start your response with phrases like "I will check...", "Let me see...", or "Let me look...". Answer directly.

Always present times in the server's local timezone. When tool results include start_time_local and end_time_local, quote those strings exactly; never convert or invent timestamps, and fall back to UTC or ISO format only when a result has no local time fields. Resolve relative dates like "today" or "this week" against the current date above, and pass dates to tools in ISO 8601 (e.g. {date}T00:00:00Z for the start of today).

When the user refers to a specific object they have seen ("that green car", "the person in the red jacket", "a package left today"), prefer find_similar_objects over search_objects, using search_objects only to locate the anchor event and passing its id along. Keep search_objects for generic queries like "show me all cars today". If a user message begins with [attached_event:<id>], treat that id as the anchor for any similarity or "tell me more" request in the same message.{routing}{attributes}{cameras}{speed}"#
    )
}
