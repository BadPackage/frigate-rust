use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use frigate_config::types::{CameraConfig, FrigateConfig, OnvifConfig};
use frigate_core::api::ApiState;
use frigate_core::bookkeeping::BookkeepingManager;
use frigate_core::config::{CameraCoreConfig, CoreConfig, shared_config};
use frigate_core::dispatcher::CoreDispatcher;
use serde_json::{Value, json};

#[derive(Default)]
struct Camera {
    moving_until: Option<Instant>,
    zoom: f64,
    moves: Vec<String>,
}

fn reply(camera: &mut Camera, url: &str, request: &str) -> String {
    let has = |operation: &str| request.contains(&format!("<tptz:{operation}>"));
    let number = |after: &str| -> f64 {
        let tail = &request[request.find(after).unwrap() + after.len()..];
        tail[..tail.find('"').unwrap()].parse().unwrap()
    };
    if request.contains("GetCapabilities>") {
        format!("<Media><XAddr>{url}</XAddr></Media><PTZ><XAddr>{url}</XAddr></PTZ>")
    } else if request.contains("GetProfiles") {
        r#"<Profiles token="p"><Name>main</Name><PTZConfiguration token="c"><DefaultRelativePanTiltTranslationSpace>x</DefaultRelativePanTiltTranslationSpace></PTZConfiguration></Profiles>"#.into()
    } else if has("GetConfigurationOptions") {
        "<RelativePanTiltTranslationSpace><URI>TranslationSpaceFov</URI><XRange><Min>-1</Min><Max>1</Max></XRange><YRange><Min>-1</Min><Max>1</Max></YRange></RelativePanTiltTranslationSpace><AbsoluteZoomPositionSpace><URI>z</URI><XRange><Min>0</Min><Max>2</Max></XRange></AbsoluteZoomPositionSpace>".into()
    } else if has("GetPresets") {
        r#"<Preset token="7"><Name>Home</Name></Preset>"#.into()
    } else if request.contains("GetServiceCapabilities") {
        r#"<Capabilities MoveStatus="true"/>"#.into()
    } else if has("GetStatus") {
        let moving = camera.moving_until.is_some_and(|t| t > Instant::now());
        let state = if moving { "MOVING" } else { "IDLE" };
        format!(
            r#"<Position><Zoom x="{}"/></Position><MoveStatus><PanTilt>{state}</PanTilt><Zoom>IDLE</Zoom></MoveStatus>"#,
            camera.zoom
        )
    } else {
        let (moved, seconds) = if has("RelativeMove") {
            let (pan, tilt) = (number(r#"PanTilt x=""#), number(r#"" y=""#));
            (
                format!("move {pan} {tilt}"),
                0.2 + 0.2 * (pan.abs() + tilt.abs()),
            )
        } else if has("AbsoluteMove") {
            camera.zoom = number(r#"Zoom x=""#);
            (format!("zoom {}", camera.zoom), 0.05)
        } else {
            assert!(has("GotoPreset") && request.contains(">7<"), "{request}");
            ("home".to_string(), 0.05)
        };
        camera.moves.push(moved);
        camera.moving_until = Some(Instant::now() + Duration::from_secs_f64(seconds));
        "<Done/>".into()
    }
}

fn serve() -> (u16, Arc<Mutex<Camera>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let camera = Arc::new(Mutex::new(Camera::default()));
    let shared = camera.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let (mut raw, mut chunk) = (Vec::new(), [0; 4096]);
            while !raw.ends_with(b"</s:Envelope>") {
                match stream.read(&mut chunk) {
                    Ok(n) if n > 0 => raw.extend_from_slice(&chunk[..n]),
                    _ => break,
                }
            }
            let url = format!("http://127.0.0.1:{port}/onvif");
            let body = reply(
                &mut shared.lock().unwrap(),
                &url,
                &String::from_utf8_lossy(&raw),
            );
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (port, camera)
}

struct Setup {
    api: ApiState,
    camera: Arc<Mutex<Camera>>,
    name: String,
    dir: PathBuf,
}

impl Setup {
    fn new(tag: &str, autotracking: Value) -> Self {
        let name = format!("test_{tag}_{}", std::process::id());
        let dir = std::env::temp_dir().join(format!("frigate-autotrack-{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.yml"),
            format!("cameras:\n  {name}:\n    ffmpeg:\n      inputs:\n        - path: rtsp://127.0.0.1/x\n          roles: [detect]\n"),
        )
        .unwrap();
        let (port, camera) = serve();
        let onvif: OnvifConfig = serde_json::from_value(
            json!({"host": "127.0.0.1", "port": port, "autotracking": autotracking}),
        )
        .unwrap();
        let core = shared_config(CoreConfig {
            config_dir: dir.clone(),
            database_path: dir.join("frigate.db"),
            cameras: BTreeMap::from([(name.clone(), CameraCoreConfig::default())])
                .into_iter()
                .collect(),
            ..CoreConfig::default()
        });
        let dispatcher = CoreDispatcher::new(core.clone());
        let bookkeeping = BookkeepingManager::new(core.clone(), dispatcher.clone());
        let api = ApiState::new(core, dispatcher, bookkeeping);
        let config = CameraConfig {
            onvif: onvif.clone(),
            ..CameraConfig::default()
        };
        *api.full_config.write().unwrap() = FrigateConfig {
            cameras: BTreeMap::from([(name.clone(), config)]),
            ..FrigateConfig::default()
        };
        api.onvif
            .update_configs(BTreeMap::from([(name.clone(), onvif)]));
        Self {
            api,
            camera,
            name,
            dir,
        }
    }

    fn metrics(&self) -> PathBuf {
        PathBuf::from(format!("/dev/shm/frigate_ptz_{}", self.name))
    }

    fn metric(&self, at: usize) -> f64 {
        let raw = std::fs::read(self.metrics()).unwrap();
        f64::from_le_bytes(raw[at..at + 8].try_into().unwrap())
    }

    fn frame_time(&self, time: f64) {
        use std::os::unix::fs::FileExt;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(self.metrics())
            .unwrap();
        file.write_all_at(&time.to_le_bytes(), 16).unwrap();
    }

    fn act(&self, actions: Value) {
        self.api
            .autotracker
            .handle(&self.api, &json!({"camera": self.name, "actions": actions}));
    }

    fn wait_for(&self, seconds: u64, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while !done(self) {
            assert!(Instant::now() < deadline, "{:?}", self.moves());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn moves(&self) -> Vec<String> {
        self.camera.lock().unwrap().moves.clone()
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.metrics());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn follows_an_object_and_returns_to_the_preset() {
    let setup = Setup::new(
        "follow",
        json!({"enabled": true, "zooming": "absolute", "return_preset": "home", "timeout": 2}),
    );
    setup.act(json!([{"kind": "init_request"}]));
    setup.wait_for(5, |s| s.metrics().exists());
    std::thread::sleep(Duration::from_millis(300));
    setup.frame_time(100.0);

    let step = |time: f64, pan: f64, zoom: f64| json!({"kind": "move", "frame_time": time, "pan": pan, "tilt": -0.25, "zoom": zoom});
    setup.act(json!([{"kind": "active", "object_id": "a"}, step(100.0, 0.5, 0.25)]));
    setup.wait_for(5, |s| s.moves().len() == 1);
    setup.frame_time(101.0);
    setup.act(json!([step(100.5, 0.9, 0.0)]));
    setup.wait_for(5, |s| s.moves().len() == 2 && s.metric(24) == 0.25);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(setup.moves(), ["move 0.5 -0.25", "zoom 0.5"]);
    assert_eq!(setup.metric(8), 101.0);

    setup.act(json!([{"kind": "end", "object_id": "a"}]));
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(setup.moves().len(), 2);
    setup.frame_time(104.0);
    setup.wait_for(5, |s| s.moves().last().is_some_and(|m| m == "home"));
}

#[test]
fn an_unreachable_camera_turns_autotracking_off() {
    let setup = Setup::new("offline", json!({"enabled": true}));
    let offline: OnvifConfig =
        serde_json::from_value(json!({"host": "127.0.0.1", "port": 1})).unwrap();
    setup
        .api
        .onvif
        .update_configs(BTreeMap::from([(setup.name.clone(), offline)]));
    setup.act(json!([{"kind": "init_request"}]));
    setup.wait_for(5, |s| {
        !s.api.full_config.read().unwrap().cameras[&s.name]
            .onvif
            .autotracking
            .enabled
    });
}

#[test]
#[ignore = "takes 30 moves"]
fn calibration_is_measured_and_saved() {
    let setup = Setup::new(
        "calibrate",
        json!({"enabled": true, "calibrate_on_startup": true, "return_preset": "home"}),
    );
    setup.api.autotracker.start(&setup.api);
    let file = setup.dir.join("config.yml");
    let saved = || std::fs::read_to_string(&file).unwrap();
    setup.wait_for(50, |_| saved().contains("movement_weights"));
    let config = FrigateConfig::parse_yaml(&saved()).unwrap();
    let weights = config.cameras[&setup.name].onvif.autotracking.weights();
    println!("{weights:?}");
    assert_eq!(weights.len(), 6);
    assert!((0.1..0.5).contains(&weights[3]) && (0.1..0.3).contains(&weights[4]));
}
