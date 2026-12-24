use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Mutex};

use frigate_config::types::FrigateConfig;
use frigate_core::api::{ApiState, build_router};
use frigate_core::bookkeeping::BookkeepingManager;
use frigate_core::config::{CameraCoreConfig, CoreConfig, shared_config};
use frigate_core::dispatcher::CoreDispatcher;
use rusqlite::params;
use serde_json::{Value, json};
use tokio::net::TcpListener;

type Requests = Arc<Mutex<Vec<Value>>>;

/// Calls every reading tool in its first turn and answers in the second.
fn model(vision: bool, requests: Requests) -> u16 {
    let app = axum::Router::new()
        .route(
            "/props",
            axum::routing::get(move || async move {
                axum::Json(json!({
                    "default_generation_settings": { "n_ctx": 8192 },
                    "modalities": { "vision": vision },
                }))
            }),
        )
        .route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
                let messages = body["messages"].as_array().unwrap();
                let first = messages.iter().all(|m| m["role"] != "tool");
                requests.lock().unwrap().push(body.clone());
                let calls: Vec<Value> = [
                    ("search_objects", json!({ "label": "car" })),
                    ("get_live_context", json!({ "camera": "front" })),
                ]
                .into_iter()
                .enumerate()
                .map(|(i, (name, arguments))| {
                    json!({
                        "id": i.to_string(),
                        "type": "function",
                        "function": { "name": name, "arguments": arguments.to_string() },
                    })
                })
                .collect();
                let message = if first {
                    json!({ "role": "assistant", "content": "", "tool_calls": calls })
                } else {
                    json!({ "role": "assistant", "content": "One car." })
                };
                axum::Json(json!({ "choices": [{ "message": message, "finish_reason": "stop" }] }))
            }),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let listener = TcpListener::from_std(listener).unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    port
}

fn live_frames(socket: &Path) {
    let listener = UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut length = [0; 4];
            stream.read_exact(&mut length).unwrap();
            let mut request = vec![0; u32::from_le_bytes(length) as usize];
            stream.read_exact(&mut request).unwrap();
            let request: Value = serde_json::from_slice(&request).unwrap();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            let live = request["op"] == "state_current_frame";
            let size = if live { 1280 * 720 * 3 } else { 0 };
            let header = json!({
                "ok": true, "found": live, "width": 1280, "height": 720,
                "frame_time": now.as_secs_f64(), "bytes": size,
            });
            let header = header.to_string();
            let _ = stream.write_all(&(header.len() as u32).to_le_bytes());
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&vec![99; size]);
        }
    });
}

fn embeddings(endpoint: &str) {
    let socket = zmq::Context::new().socket(zmq::REP).unwrap();
    socket.bind(endpoint).unwrap();
    std::thread::spawn(move || {
        while let Ok(Ok(request)) = socket.recv_string(0) {
            let request: Value = serde_json::from_str(&request).unwrap();
            let reply = if request[0] == "search_thumbnail" {
                json!([["car1", 0.0], ["car2", 0.8], ["cat", 0.1]])
            } else {
                json!([["car2", 0.2], ["car3", 0.4]])
            };
            socket.send(reply.to_string().as_str(), 0).unwrap();
        }
    });
}

fn at(text: &str) -> f64 {
    let local: jiff::civil::DateTime = text.parse().unwrap();
    let zoned = local
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .unwrap();
    zoned.timestamp().as_second() as f64
}

#[tokio::test(flavor = "multi_thread")]
async fn the_model_looks_things_up_with_its_tools() {
    let dir = std::env::temp_dir().join(format!("frigate-chat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("clips/faces/Ana")).unwrap();
    std::fs::create_dir_all(dir.join("clips/faces/train")).unwrap();
    let socket = dir.join("enrichment.sock");
    // this file has one test, so nothing else reads it
    unsafe { std::env::set_var("FRIGATE_ENRICHMENT_SOCKET", &socket) };
    live_frames(&socket);
    let endpoint = format!("ipc://{}/embeddings", dir.display());
    embeddings(&endpoint);

    let core = shared_config(CoreConfig {
        config_dir: dir.clone(),
        database_path: dir.join("frigate.db"),
        clips_dir: dir.join("clips"),
        thumb_dir: dir.join("clips/thumbs"),
        face_dir: dir.join("clips/faces"),
        cache_dir: dir.join("cache"),
        embeddings_endpoint: endpoint,
        cameras: [
            ("front".to_string(), CameraCoreConfig::default()),
            ("back".to_string(), CameraCoreConfig::default()),
        ]
        .into(),
        ..CoreConfig::default()
    });
    let dispatcher = CoreDispatcher::new(core.clone());
    let bookkeeping = BookkeepingManager::new(core.clone(), dispatcher.clone());
    let db = bookkeeping.ensure_db(false).unwrap();
    let api = ApiState::new(core, dispatcher, bookkeeping);
    let camera = |zones: Value| {
        json!({
            "ffmpeg": { "inputs": [{ "path": "rtsp://127.0.0.1/x", "roles": ["detect"] }] },
            "objects": { "track": ["person", "car"] },
            "face_recognition": { "enabled": true },
            "zones": zones,
        })
    };
    let mut config: FrigateConfig = serde_json::from_value(json!({
        "semantic_search": { "enabled": true },
        "profiles": { "away": {} },
        "cameras": {
            "front": camera(json!({ "drive": { "friendly_name": "Driveway", "coordinates": "0,0,1,0,1,1" } })),
            "back": camera(json!({})),
        },
    }))
    .unwrap();
    config.lpr.enabled = true;
    let plates = json!({ "Ana's car": ["ABC123"] });
    config.lpr.extra.insert("known_plates".into(), plates);
    *api.full_config.write().unwrap() = config;
    api.dispatcher
        .snapshots
        .write()
        .unwrap()
        .camera_activity
        .insert(
            "front".into(),
            json!({ "objects": [{ "label": "person-verified", "sub_label": "Ana", "stationary": false, "current_zones": ["drive"] }] }),
        );

    let noon = at("2025-03-15T12:00:00");
    let thumbnail = {
        use base64::Engine;
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(40, 30)
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        base64::engine::general_purpose::STANDARD.encode(jpeg.into_inner())
    };
    for (id, label, camera, start, zones) in [
        ("car1", "car", "front", noon, "[\"drive\"]"),
        ("car2", "car", "front", noon + 60.0, "[\"drive\"]"),
        ("car3", "car", "back", noon + 120.0, "[]"),
        ("cat", "cat", "front", noon, "[]"),
    ] {
        db.lock()
            .execute(
                "INSERT INTO event (id, label, camera, start_time, end_time, top_score, score, false_positive, zones, thumbnail, has_clip, has_snapshot, data)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0.9, 0.9, 0, ?6, ?7, 1, 0, '{}')",
                params![id, label, camera, start, start + 5.0, zones, thumbnail],
            )
            .unwrap();
    }
    for (id, data) in [
        (
            "rev1",
            json!({ "objects": ["car"], "zones": ["drive"], "audio": [] }),
        ),
        (
            "rev2",
            json!({ "objects": ["car"], "metadata": { "title": "Parcel", "scene": "A van stops.", "potential_threat_level": 1 } }),
        ),
    ] {
        db.lock()
            .execute(
                "INSERT INTO reviewsegment (id, camera, start_time, end_time, severity, thumb_path, data)
                 VALUES (?1, 'front', ?2, ?3, 'alert', '', ?4)",
                params![id, noon, noon + 9.6, data.to_string()],
            )
            .unwrap();
    }

    let requests = Requests::default();
    let provider = |vision: bool| {
        let port = model(vision, requests.clone());
        let provider = serde_json::from_value(json!({
            "provider": "llamacpp",
            "base_url": format!("http://127.0.0.1:{port}"),
            "model": "m",
            "roles": ["chat"],
        }));
        let providers = BTreeMap::from([("local".to_string(), provider.unwrap())]);
        api.genai.update_providers(providers);
    };
    provider(true);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let router = build_router(api.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });
    let post = |path: &str, body: Value| -> (u16, Value) {
        tokio::task::block_in_place(|| {
            let agent = ureq::Agent::config_builder()
                .http_status_as_error(false)
                .build()
                .new_agent();
            let mut reply = agent
                .post(&format!("{base}{path}"))
                .header("remote-user", "admin")
                .header("remote-role", "admin")
                .header("x-csrf-token", "1")
                .content_type("application/json")
                .send(body.to_string())
                .unwrap();
            let text = reply.body_mut().read_to_string().unwrap();
            let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
            (reply.status().as_u16(), body)
        })
    };
    let run = |tool: &str, arguments: Value| {
        post(
            "/chat/execute",
            json!({ "tool_name": tool, "arguments": arguments }),
        )
    };
    let ids = |events: &Value| -> Vec<String> {
        let events = events.as_array().unwrap_or_else(|| panic!("{events}"));
        let ids = events.iter().map(|e| e["id"].as_str().unwrap().to_string());
        ids.collect()
    };

    let cars = json!({ "label": "car", "zones": ["driveway"], "after": "2025-03-15T12:00:30Z" });
    let (_, found) = run("search_objects", cars);
    assert_eq!(ids(&found), ["car2"]);
    assert_eq!(found[0]["start_time_local"], "2025-03-15 12:01:00 PM");
    let (status, reply) = run("search_objects", json!({ "after": "noon" }));
    assert_eq!(status, 400, "{reply}");
    let red = json!({ "semantic_query": "red car", "camera": "front" });
    assert_eq!(ids(&run("search_objects", red).1), ["car1", "cat", "car2"]);

    let (_, similar) = run("find_similar_objects", json!({ "event_id": "car1" }));
    assert_eq!(similar["anchor"]["id"], "car1");
    assert_eq!(ids(&similar["results"]), ["car3", "car2"]);
    let visual = json!({ "event_id": "car1", "similarity_mode": "visual", "min_score": 0.7 });
    let (_, similar) = run("find_similar_objects", visual);
    assert_eq!(similar["results"], json!([]));

    let (_, names) = run("get_categorized_object_names", json!({}));
    let names = &names["names"];
    assert_eq!(names["person"], json!(["Ana", "amazon"]));
    assert_eq!(names["car"][0], "Ana's car");

    let span = json!({ "after": "2025-03-15T11:00:00", "before": "2025-03-15T13:00:00" });
    let (_, recap) = run("get_recap", span);
    assert_eq!(recap["events"][0]["zones"], json!(["drive"]));
    assert_eq!(recap["events"][0]["duration_seconds"], 10);
    assert_eq!(recap["events"][1]["description"], "A van stops.");
    assert_eq!(recap["events"][1]["threat_level"], "needs_review");
    let empty = json!({ "after": "2025-03-15T11:00:00", "before": "2025-03-15T11:30:00" });
    assert_eq!(run("get_recap", empty).1["events"], json!([]));

    let (_, profiles) = run("get_profile_status", json!({}));
    assert_eq!(profiles["profiles"][0]["name"], "away");

    let (_, case) = post("/cases", json!({ "name": "Theft" }));
    let (_, cases) = run("get_export_cases", json!({}));
    assert_eq!(cases["cases"][0]["id"], case["id"]);
    assert_eq!(cases["cases"][0]["export_count"], 0);
    let clip = json!({ "camera": "front", "start_time": "2025-03-15T12:00:00", "end_time": "2025-03-15T12:01:00" });
    let (status, reply) = run("create_export", clip);
    let message = reply["message"].as_str().unwrap();
    assert!(
        status == 400 && message.contains("No recordings"),
        "{reply}"
    );

    let detect = |feature: &str, value: &str| {
        run(
            "set_camera_state",
            json!({ "camera": "*", "feature": feature, "value": value }),
        )
    };
    assert_eq!(detect("record", "off").0, 200);
    assert!(!api.cfg().cameras["back"].record.enabled);
    assert_eq!(detect("detect", "maybe").0, 400);
    assert_eq!(detect("profile", "holiday").0, 400);
    assert_eq!(run("get_live_context", json!({ "camera": "attic" })).0, 400);

    let ask = json!({ "messages": [{ "role": "user", "content": "Any cars?" }], "stream": false });
    let (_, reply) = post("/chat/completion", ask.clone());
    assert_eq!(reply["message"]["content"], "One car.", "{reply}");
    let sent = requests.lock().unwrap().clone();
    let messages = sent[1]["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        ["system", "user", "assistant", "tool", "tool", "user"]
    );
    let system = messages[0]["content"].as_str().unwrap();
    assert!(system.contains("Front (ID: front, zones: Driveway (ID: drive))"));
    let found: Value = serde_json::from_str(messages[3]["content"].as_str().unwrap()).unwrap();
    assert_eq!(ids(&found), ["car3", "car2", "car1"]);
    assert!(found[0].get("data").is_none());
    let live: Value = serde_json::from_str(messages[4]["content"].as_str().unwrap()).unwrap();
    assert_eq!(live["detections"][0]["label"], "person");
    let image = messages[5]["content"][1]["image_url"]["url"].as_str();
    assert!(image.unwrap().starts_with("data:image/jpeg;base64,"));
    assert_eq!(reply["messages"].as_array().unwrap().len(), 7);
    let tools = sent[0]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 12);
    assert!(tools.iter().all(|tool| tool.get("access").is_none()));

    assert_eq!(
        run("get_event_image", json!({ "event_id": "car1" })).1["image"],
        "thumbnail"
    );

    // a model that only reads text is sent no image
    provider(false);
    requests.lock().unwrap().clear();
    let (_, reply) = post("/chat/completion", ask);
    assert_eq!(reply["message"]["content"], "One car.");
    let sent = requests.lock().unwrap().clone();
    assert_eq!(sent[1]["messages"].as_array().unwrap().len(), 5);
    assert_eq!(run("get_event_image", json!({ "event_id": "car1" })).0, 400);
    let _ = std::fs::remove_dir_all(&dir);
}
