use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use frigate_config::types::FrigateConfig;
use frigate_core::api::ApiState;
use frigate_core::bookkeeping::BookkeepingManager;
use frigate_core::config::{CameraCoreConfig, CoreConfig, shared_config};
use frigate_core::db::CoreDb;
use frigate_core::dispatcher::CoreDispatcher;
use frigate_core::genai::descriptions;
use frigate_core::genai::monitor::WatchJob;
use frigate_core::ipc::{CoreIpcServer, start_detection_proxy};
use rusqlite::params;
use serde_json::{Value, json};

const SIZE: (usize, usize) = (640, 360);
const REVIEW: &str = r#"{"title": "person at the door", "scene": "A person walks up.", "shortSummary": "Someone came.", "confidence": 0.8, "potential_threat_level": 1, "observations": ["a person appears"]}"#;

type Requests = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

fn answer(path: &str, body: &[u8]) -> (u16, String) {
    let request: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let text = request.to_string();
    let vector = vec![0.5; 4];
    let chat = |content: &str| {
        let reply = json!({
            "message": { "content": content },
            "prompt_eval_count": if text.contains("images") { 110 } else { 10 },
            "usage": { "prompt_tokens": if text.contains("image_url") { 110 } else { 10 } },
            "choices": [{ "message": { "role": "assistant", "content": content }, "finish_reason": "stop" }],
        });
        (200, reply.to_string())
    };
    match path {
        "/api/embed" => {
            std::thread::sleep(Duration::from_secs(1));
            (200, json!({ "embeddings": [vector] }).to_string())
        }
        "/v1/embeddings" => (
            200,
            json!({ "data": [{ "index": 0, "embedding": [vector] }] }).to_string(),
        ),
        "/v1/audio/transcriptions" => (404, "{}".to_string()),
        _ if text.contains("input_audio") => chat(" hello there "),
        _ if text.contains("You are monitoring a security camera") => chat(
            r#"{"condition_met": true, "next_run_in": 5, "reasoning": "seen", "notification_message": "It is here."}"#,
        ),
        _ if text.contains("Events:") => chat("# Summary"),
        _ if text.contains("shortSummary") => chat(REVIEW),
        "/api/chat" | "/v1/chat/completions" => chat("A person is delivering a parcel. "),
        _ => (404, "{}".to_string()),
    }
}

fn provider() -> (u16, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Requests::default();
    let log = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, log) = (stream.unwrap(), log.clone());
            std::thread::spawn(move || {
                let (mut raw, mut chunk) = (Vec::new(), [0; 65536]);
                let (head, length) = loop {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&raw[..end]).to_lowercase();
                    let length = head
                        .split("content-length: ")
                        .nth(1)
                        .map_or(0, |v| v.lines().next().unwrap().trim().parse().unwrap());
                    break (end + 4, length);
                };
                while raw.len() < head + length {
                    let n = stream.read(&mut chunk).unwrap();
                    raw.extend_from_slice(&chunk[..n]);
                }
                let first = String::from_utf8_lossy(&raw[..head]).to_string();
                let path = first.split(' ').nth(1).unwrap().to_string();
                let body = raw[head..].to_vec();
                let (status, reply) = answer(&path, &body);
                log.lock().unwrap().push((path, body));
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            });
        }
    });
    (port, requests)
}

struct Setup {
    api: ApiState,
    requests: Requests,
    name: String,
    dir: PathBuf,
    db: CoreDb,
}

impl Setup {
    fn new(tag: &str, provider_name: &str) -> Self {
        let name = format!("genai_{tag}_{}", std::process::id());
        let dir = std::env::temp_dir().join(format!("frigate-{name}"));
        for sub in ["clips/thumbs", "clips/review", "cache/preview_frames"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let (port, requests) = provider();
        let mut core = CoreConfig {
            config_dir: dir.clone(),
            database_path: dir.join("frigate.db"),
            clips_dir: dir.join("clips"),
            thumb_dir: dir.join("clips/thumbs"),
            cache_dir: dir.join("cache"),
            cameras: [(name.clone(), CameraCoreConfig::default())].into(),
            ..CoreConfig::default()
        };
        core.ipc.proxy_pub = format!("ipc://{}/pub", dir.display());
        core.ipc.proxy_sub = format!("ipc://{}/sub", dir.display());
        let core = shared_config(core);
        let dispatcher = CoreDispatcher::new(core.clone());
        let bookkeeping = BookkeepingManager::new(core.clone(), dispatcher.clone());
        let db = bookkeeping.ensure_db(false).unwrap();
        let api = ApiState::new(core, dispatcher, bookkeeping);
        let camera = json!({
            "detect": { "width": SIZE.0, "height": SIZE.1 },
            "ffmpeg": { "inputs": [{ "path": "rtsp://127.0.0.1/x", "roles": ["detect"] }] },
            "objects": { "genai": { "enabled": true, "prompt": "What does the {label} do?" } },
            "review": { "genai": { "enabled": true, "frame_mode": "annotated_frames" } },
        });
        let config: FrigateConfig =
            serde_json::from_value(json!({ "cameras": { name.clone(): camera } })).unwrap();
        *api.full_config.write().unwrap() = config;
        api.genai.update_providers(BTreeMap::from([(
            "local".to_string(),
            serde_json::from_value(json!({
                "provider": provider_name,
                "base_url": format!("http://127.0.0.1:{port}"),
                "model": "m",
                "provider_options": { "options": { "num_ctx": 20000 } },
                "roles": ["descriptions", "chat", "embeddings", "transcribe"],
            }))
            .unwrap(),
        )]));
        Self {
            api,
            requests,
            name,
            dir,
            db,
        }
    }

    fn sql(&self, sql: &str, params: impl rusqlite::Params) {
        self.db.lock().execute(sql, params).unwrap();
    }

    fn add_event(&self, id: &str, start: f64) {
        self.sql(
            "INSERT INTO event (id, label, camera, start_time, end_time, top_score, score, false_positive, zones, thumbnail, has_clip, has_snapshot, data)
             VALUES (?1, 'person', ?2, ?3, ?4, 0.9, 0.9, 0, '[]', '', 1, 0, ?5)",
            params![id, self.name, start, start + 5.0, json!({
                "type": "object",
                "path_data": [[[0.1, 0.5], start], [[0.5, 0.5], start + 1.0]],
            }).to_string()],
        );
    }

    fn data(&self, table: &str, id: &str) -> Value {
        let sql = format!("SELECT data FROM {table} WHERE id = ?1");
        let text: String = self
            .db
            .lock()
            .query_row(&sql, [id], |row| row.get(0))
            .unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn sent(&self, path: &str) -> Vec<Value> {
        let requests = self.requests.lock().unwrap();
        let matching = requests.iter().filter(|(p, _)| p == path);
        matching
            .map(|(_, body)| serde_json::from_slice(body).unwrap())
            .collect()
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        for end in ["_frame0", "_frame_times"] {
            let _ = std::fs::remove_file(format!("/dev/shm/{}{end}", self.name));
        }
    }
}

fn until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "no {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn dimensions(b64: &str) -> (u32, u32) {
    let image = image::load_from_memory(&B64.decode(b64).unwrap()).unwrap();
    (image.width(), image.height())
}

#[test]
fn objects_and_reviews_are_described_when_they_end() {
    let setup = Setup::new("bus", "ollama");
    let name = &setup.name;
    let ipc = setup.api.cfg().ipc.clone();
    start_detection_proxy(&ipc.proxy_pub, &ipc.proxy_sub).unwrap();

    std::fs::write(
        format!("/dev/shm/{name}_frame0"),
        vec![120u8; SIZE.0 * SIZE.1 * 3 / 2],
    )
    .unwrap();
    std::fs::write(
        format!("/dev/shm/{name}_frame_times"),
        1000.5f64.to_ne_bytes(),
    )
    .unwrap();
    for (index, time) in [990.0, 999.5, 1001.0, 1003.0, 1005.5, 1010.0]
        .iter()
        .enumerate()
    {
        image::RgbImage::from_pixel(320, 180, image::Rgb([index as u8 * 40; 3]))
            .save(
                setup
                    .dir
                    .join(format!("cache/preview_frames/preview_{name}-{time}.webp")),
            )
            .unwrap();
    }
    setup.add_event("ev", 1000.0);
    setup.sql(
        "INSERT INTO reviewsegment (id, camera, start_time, end_time, severity, thumb_path, data)
         VALUES ('rev', ?1, 1000.0, 1005.0, 'alert', '', '{\"objects\":[\"person\"],\"zones\":[],\"detections\":[\"ev\"]}')",
        [name],
    );
    descriptions::start(setup.api.clone());
    std::thread::sleep(Duration::from_millis(300));

    let bus = &setup.api.dispatcher;
    let object = json!({ "id": "ev", "label": "person", "box": [300, 100, 340, 200] });
    bus.publish_bus("event/none", json!([]));
    std::thread::sleep(Duration::from_millis(300));
    bus.publish_bus(
        "event/update",
        json!([
            "tracked_object",
            "update",
            name,
            format!("{name}_frame0"),
            object,
            1000.5
        ]),
    );
    bus.publish_bus("event/finalized", json!(["ev", name, true]));
    let after = json!({ "id": "rev", "camera": name, "severity": "alert" });
    bus.publish_bus(
        &format!("review/{name}"),
        json!({ "type": "end", "before": after, "after": after }),
    );

    let description = until("object description", || {
        setup.data("event", "ev")["description"]
            .as_str()
            .map(String::from)
    });
    assert_eq!(description, "A person is delivering a parcel.");
    let metadata = until("review metadata", || {
        Some(setup.data("reviewsegment", "rev")["metadata"].take()).filter(|m| !m.is_null())
    });
    assert_eq!(metadata["title"], "Person at the door");
    assert_eq!(metadata["potential_threat_level"], 1);

    let chats = setup.sent("/api/chat");
    let about = |text: &str| {
        let found = chats
            .iter()
            .find(|c| c["messages"][0]["content"].as_str().unwrap().contains(text));
        found.unwrap_or_else(|| panic!("no request with {text}"))
    };
    let object = &about("What does the person do?")["messages"][0];
    assert_eq!(object["images"].as_array().unwrap().len(), 1);
    assert_eq!(dimensions(object["images"][0].as_str().unwrap()).1, 500);

    let review = about("Frame 1 of ");
    let message = &review["messages"][0];
    let images = message["images"].as_array().unwrap();
    assert_eq!(images.len(), 4);
    assert_eq!(dimensions(images[0].as_str().unwrap()), (320, 180));
    let prompt = message["content"].as_str().unwrap();
    assert_eq!(prompt.matches("[img]").count(), 4);
    assert!(prompt.contains("[tracker] a person first detected at the left of the frame"));
    assert!(review["format"]["properties"]["title"].is_object());
    assert!(
        review["format"]["properties"]["scene"]
            .get("description")
            .is_none()
    );

    let summary = descriptions::summarize(&setup.api, 900.0, 1100.0).unwrap();
    assert_eq!(summary, "# Summary");
    let empty = descriptions::summarize(&setup.api, 1.0, 2.0).unwrap();
    assert!(empty.starts_with("No activity"));
}

#[test]
fn a_slow_provider_does_not_hold_up_other_requests() {
    let setup = Setup::new("ipc", "ollama");
    let endpoint = format!("ipc://{}/comms", setup.dir.display());
    let _server = CoreIpcServer::start_with_api(
        endpoint.clone(),
        setup.api.dispatcher.clone(),
        setup.api.bookkeeping.clone(),
        Some(setup.api.clone()),
    )
    .unwrap();
    let ask = |request: Value| -> Value {
        let socket = zmq::Context::new().socket(zmq::REQ).unwrap();
        let _ = socket.set_rcvtimeo(10_000);
        let _ = socket.set_req_correlate(true);
        socket.connect(&endpoint).unwrap();
        socket.send(request.to_string().as_str(), 0).unwrap();
        serde_json::from_str(&socket.recv_string(0).unwrap().unwrap()).unwrap()
    };
    std::thread::scope(|scope| {
        let slow = scope
            .spawn(|| ask(json!(["genai_embed", { "embedding_type": "text", "inputs": ["cat"] }])));
        std::thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        ask(json!(["nothing", {}]));
        assert!(started.elapsed() < Duration::from_millis(500));
        let vectors = slow.join().unwrap();
        assert_eq!(vectors[0].as_array().unwrap().len(), 768);
        assert_eq!(vectors[0][0], 0.5);
    });
    assert_eq!(
        ask(json!(["genai_transcribe", { "audio_b64": B64.encode("x") }])),
        Value::Null
    );
}

#[test]
fn llama_cpp_embeds_and_transcribes() {
    use frigate_core::genai::EmbedInput;
    let setup = Setup::new("llama", "llamacpp");
    let (_, _, client) = setup.api.genai.client_for_role("embeddings").unwrap();
    let vectors = client.embed(&[EmbedInput::Text("cat".into())]);
    assert_eq!(
        client.transcribe(b"RIFF", Some("en")).unwrap(),
        "hello there"
    );
    assert_eq!(client.image_tokens(320, 180), 100.0);
    assert_eq!(vectors.unwrap()[0].len(), 768);
}

#[test]
fn a_watch_ends_when_its_condition_is_met() {
    let setup = Setup::new("watch", "llamacpp");
    let socket = setup.dir.join("enrichment.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut length = [0; 4];
            stream.read_exact(&mut length).unwrap();
            let mut request = vec![0; u32::from_le_bytes(length) as usize];
            stream.read_exact(&mut request).unwrap();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            let header = json!({
                "ok": true, "found": true, "width": 1280, "height": 720,
                "frame_time": now.as_secs_f64(), "bytes": 1280 * 720 * 3,
            })
            .to_string();
            stream
                .write_all(&(header.len() as u32).to_le_bytes())
                .unwrap();
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(&vec![99; 1280 * 720 * 3]).unwrap();
        }
    });
    // no other test in this file reads it
    unsafe { std::env::set_var("FRIGATE_ENRICHMENT_SOCKET", &socket) };

    let job = WatchJob {
        camera: setup.name.clone(),
        condition: "a parcel arrives".into(),
        max_duration_minutes: 1,
        ..WatchJob::default()
    };
    let monitor = &setup.api.genai.monitor;
    let id = monitor.start(&setup.api, job).unwrap();
    let done = until("watch result", || {
        monitor.job().filter(|job| job.status != "running")
    });
    assert_eq!((done.id, done.status), (id, "success"));
    assert_eq!(done.notification_message, "It is here.");
    assert!(!monitor.stop());
    let sent = setup.sent("/v1/chat/completions");
    let image = &sent[0]["messages"][1]["content"][1]["image_url"]["url"];
    let image = image.as_str().unwrap().split_once(',').unwrap().1;
    assert_eq!(dimensions(image).1, 480);
}
