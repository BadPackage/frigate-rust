//! ONVIF SOAP 1.2 requests adjust for camera clock skew and fall back from
//! WS-Security `PasswordDigest` to `PasswordText`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64_STD;
use frigate_config::types::OnvifConfig;
use rand::RngExt;
use regex::Regex;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

const SOAP_ENV: &str = "http://www.w3.org/2003/05/soap-envelope";
const WSSE_NS: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd";
const WSU_NS: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd";
const PW_DIGEST_TYPE: &str = "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest";
const PW_TEXT_TYPE: &str = "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordText";
const NONCE_ENC: &str = "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary";

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Build the WS-Security `<wsse:Security>` SOAP header (`PasswordDigest` or `PasswordText`).
pub fn build_wsse_header(
    username: &str,
    password: &str,
    encrypt: bool,
    time_offset_secs: i64,
) -> String {
    if username.is_empty() {
        return String::new();
    }
    let user_esc = xml_escape(username);
    if !encrypt {
        let pass_esc = xml_escape(password);
        return format!(
            r#"<wsse:Security s:mustUnderstand="true" xmlns:wsse="{WSSE_NS}"><wsse:UsernameToken><wsse:Username>{user_esc}</wsse:Username><wsse:Password Type="{PW_TEXT_TYPE}">{pass_esc}</wsse:Password></wsse:UsernameToken></wsse:Security>"#
        );
    }

    let mut nonce = [0u8; 16];
    rand::rng().fill(&mut nonce);
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
        + time_offset_secs;
    let created = jiff::Timestamp::from_second(now_secs)
        .map(|t| t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string());

    let mut hasher = Sha1::new();
    hasher.update(nonce);
    hasher.update(created.as_bytes());
    hasher.update(password.as_bytes());
    let digest_b64 = B64_STD.encode(hasher.finalize());
    let nonce_b64 = B64_STD.encode(nonce);

    format!(
        r#"<wsse:Security s:mustUnderstand="true" xmlns:wsse="{WSSE_NS}" xmlns:wsu="{WSU_NS}"><wsse:UsernameToken><wsse:Username>{user_esc}</wsse:Username><wsse:Password Type="{PW_DIGEST_TYPE}">{digest_b64}</wsse:Password><wsse:Nonce EncodingType="{NONCE_ENC}">{nonce_b64}</wsse:Nonce><wsu:Created>{created}</wsu:Created></wsse:UsernameToken></wsse:Security>"#
    )
}

fn soap_envelope(header: &str, body: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><s:Envelope xmlns:s="{SOAP_ENV}" xmlns:tds="http://www.onvif.org/ver10/device/wsdl" xmlns:trt="http://www.onvif.org/ver10/media/wsdl" xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl" xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema"><s:Header>{header}</s:Header><s:Body>{body}</s:Body></s:Envelope>"#
    )
}

fn soap_post(url: &str, envelope: &str, timeout: Duration) -> Result<String, String> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut resp = agent
        .post(url)
        .header("Content-Type", "application/soap+xml; charset=utf-8")
        .send(envelope)
        .map_err(|e| format!("ONVIF transport error: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("ONVIF read error: {e}"))?;
    if status >= 400 || text.contains(":Fault>") || text.contains("<Fault>") {
        return Err(format!("ONVIF SOAP fault (HTTP {status})"));
    }
    Ok(text)
}

fn extract_tag_text(xml: &str, local_name: &str) -> Option<String> {
    let pattern = format!(
        r"<(?:[A-Za-z0-9_-]+:)?{local_name}[^>]*>([^<]+)</(?:[A-Za-z0-9_-]+:)?{local_name}>"
    );
    let re = Regex::new(&pattern).ok()?;
    re.captures(xml).map(|c| c[1].trim().to_string())
}

fn extract_all_blocks(xml: &str, local_name: &str) -> Vec<String> {
    let pattern = format!(
        r"(?s)<(?:[A-Za-z0-9_-]+:)?{local_name}\b[^>]*>.*?</(?:[A-Za-z0-9_-]+:)?{local_name}>"
    );
    let Ok(re) = Regex::new(&pattern) else {
        return Vec::new();
    };
    re.find_iter(xml).map(|m| m.as_str().to_string()).collect()
}

fn extract_attr(tag_xml: &str, attr: &str) -> Option<String> {
    let pattern = format!(r#"\b{attr}="([^"]+)""#);
    let re = Regex::new(&pattern).ok()?;
    re.captures(tag_xml).map(|c| c[1].to_string())
}

#[derive(Debug, Clone)]
pub struct CameraOnvifState {
    pub active: bool,
    pub device_url: String,
    pub media_url: String,
    pub ptz_url: Option<String>,
    pub imaging_url: Option<String>,
    pub username: String,
    pub password: String,
    pub encrypt: bool,
    pub time_offset: i64,
    pub profile_token: String,
    pub video_source_token: Option<String>,
    pub features: Vec<String>,
    pub presets: BTreeMap<String, String>,
    pub profiles: Vec<(String, String)>,
    pub fov_range: Option<((f64, f64), (f64, f64))>,
    pub fov_space_uri: Option<String>,
    pub zoom_range: Option<(f64, f64)>,
    pub init_failures: u32,
    pub last_failure: Option<Instant>,
}

impl CameraOnvifState {
    fn has_feature(&self, name: &str) -> bool {
        self.features.iter().any(|f| f == name)
    }

    fn send_authed(&self, url: &str, body: &str) -> Result<String, String> {
        let hdr = build_wsse_header(
            &self.username,
            &self.password,
            self.encrypt,
            self.time_offset,
        );
        let env = soap_envelope(&hdr, body);
        soap_post(url, &env, Duration::from_secs(5))
    }

    fn ptz_request(&self, operation: &str, content: &str) -> Result<String, String> {
        let url = self
            .ptz_url
            .as_deref()
            .ok_or("PTZ service not supported on camera")?;
        let token = xml_escape(&self.profile_token);
        self.send_authed(
            url,
            &format!("<tptz:{operation}><tptz:ProfileToken>{token}</tptz:ProfileToken>{content}</tptz:{operation}>"),
        )
    }

    /// Pan and tilt by -1 to 1, where 1 is half the field of view.
    pub fn relative_move(&self, pan: f64, tilt: f64, zoom: f64) -> Result<(), String> {
        let (Some((x, y)), Some(space)) = (self.fov_range, self.fov_space_uri.as_deref()) else {
            return Err("Relative moves are not supported by the camera".to_string());
        };
        let scale =
            |v: f64, (min, max): Range| min + (v.clamp(-1.0, 1.0) + 1.0) * 0.5 * (max - min);
        let (pan, tilt) = (scale(pan, x), scale(tilt, y));
        let space = xml_escape(space);
        let (zoom_move, zoom_speed) = if zoom != 0.0 && self.has_feature("zoom-r") {
            (format!(r#"<tt:Zoom x="{zoom}"/>"#), r#"<tt:Zoom x="1"/>"#)
        } else {
            (String::new(), "")
        };
        self.ptz_request(
            "RelativeMove",
            &format!(
                r#"<tptz:Translation><tt:PanTilt x="{pan}" y="{tilt}" space="{space}"/>{zoom_move}</tptz:Translation><tptz:Speed><tt:PanTilt x="1" y="1"/>{zoom_speed}</tptz:Speed>"#
            ),
        )
        .map(|_| ())
    }

    /// Zoom to a level from 0 (all the way out) to 1.
    pub fn zoom_to(&self, level: f64) -> Result<(), String> {
        let (min, max) = self
            .zoom_range
            .ok_or("Absolute zoom is not supported by the camera")?;
        let zoom = min + level.clamp(0.0, 1.0) * (max - min);
        self.ptz_request(
            "AbsoluteMove",
            &format!(
                r#"<tptz:Position><tt:Zoom x="{zoom}"/></tptz:Position><tptz:Speed><tt:Zoom x="1"/></tptz:Speed>"#
            ),
        )
        .map(|_| ())
    }

    pub fn goto_preset(&self, name: &str) -> Result<(), String> {
        let token = self
            .presets
            .get(&name.to_ascii_lowercase())
            .ok_or_else(|| format!("Preset '{name}' not found"))?;
        let token = xml_escape(token);
        self.ptz_request(
            "GotoPreset",
            &format!("<tptz:PresetToken>{token}</tptz:PresetToken>"),
        )
        .map(|_| ())
    }

    pub fn reports_move_status(&self) -> bool {
        self.ptz_url
            .as_deref()
            .and_then(|url| self.send_authed(url, "<tptz:GetServiceCapabilities/>").ok())
            .and_then(|xml| extract_attr(&xml, "MoveStatus"))
            .is_some_and(|v| v == "true" || v == "1")
    }

    pub fn status(&self) -> Result<PtzStatus, String> {
        parse_status(&self.ptz_request("GetStatus", "")?, self.zoom_range)
            .ok_or_else(|| "The camera does not report whether it is moving".to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PtzStatus {
    pub moving: bool,
    /// From 0 (all the way out) to 1.
    pub zoom: Option<f64>,
}

fn parse_status(xml: &str, zoom_range: Option<Range>) -> Option<PtzStatus> {
    let status = extract_all_blocks(xml, "MoveStatus").into_iter().next()?;
    let pan_tilt = extract_tag_text(&status, "PanTilt")
        .or_else(|| extract_tag_text(&status, "MoveStatus"))
        .filter(|s| s == "IDLE" || s == "MOVING")?;
    let zooming = extract_tag_text(&status, "Zoom").is_some_and(|s| s != "IDLE");
    let zoom = zoom_range.and_then(|(min, max)| {
        let position = extract_all_blocks(xml, "Position").into_iter().next()?;
        let tag = Regex::new(r"<(?:[A-Za-z0-9_-]+:)?Zoom\b[^>]*>").ok()?;
        let level: f64 = extract_attr(tag.find(&position)?.as_str(), "x")?
            .parse()
            .ok()?;
        (max > min).then(|| ((level - min) / (max - min)).clamp(0.0, 1.0))
    });
    Some(PtzStatus {
        moving: pan_tilt == "MOVING" || zooming,
        zoom,
    })
}

/// ONVIF PTZ controller managing all configured ONVIF cameras.
pub struct OnvifController {
    configs: RwLock<BTreeMap<String, OnvifConfig>>,
    states: Mutex<HashMap<String, CameraOnvifState>>,
}

impl OnvifController {
    pub fn new(configs: BTreeMap<String, OnvifConfig>) -> Arc<Self> {
        Arc::new(Self {
            configs: RwLock::new(configs),
            states: Mutex::new(HashMap::new()),
        })
    }

    pub fn update_configs(&self, configs: BTreeMap<String, OnvifConfig>) {
        if let Ok(mut guard) = self.configs.write() {
            *guard = configs;
        }
        if let Ok(mut st) = self.states.lock() {
            st.clear();
        }
    }

    pub fn ensure_initialized(&self, camera_name: &str) -> Result<CameraOnvifState, String> {
        {
            let states = self.states.lock().map_err(|_| "lock poisoned")?;
            if let Some(st) = states.get(camera_name) {
                if st.active {
                    return Ok(st.clone());
                }
                if st.init_failures >= 5
                    && st
                        .last_failure
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(900))
                {
                    return Err("ONVIF initialization temporarily backed off".to_string());
                }
            }
        }

        let cfg = self
            .configs
            .read()
            .ok()
            .and_then(|m| m.get(camera_name).cloned())
            .ok_or_else(|| format!("ONVIF not configured for camera '{camera_name}'"))?;
        if cfg.host.trim().is_empty() {
            return Err(format!(
                "ONVIF host not configured for camera '{camera_name}'"
            ));
        }

        match init_camera_onvif(&cfg) {
            Ok(state) => {
                if let Ok(mut states) = self.states.lock() {
                    states.insert(camera_name.to_string(), state.clone());
                }
                Ok(state)
            }
            Err(e) => {
                if let Ok(mut states) = self.states.lock() {
                    let entry =
                        states
                            .entry(camera_name.to_string())
                            .or_insert_with(|| CameraOnvifState {
                                active: false,
                                device_url: String::new(),
                                media_url: String::new(),
                                ptz_url: None,
                                imaging_url: None,
                                username: String::new(),
                                password: String::new(),
                                encrypt: true,
                                time_offset: 0,
                                profile_token: String::new(),
                                video_source_token: None,
                                features: Vec::new(),
                                presets: BTreeMap::new(),
                                profiles: Vec::new(),
                                fov_range: None,
                                fov_space_uri: None,
                                zoom_range: None,
                                init_failures: 0,
                                last_failure: None,
                            });
                    entry.init_failures += 1;
                    entry.last_failure = Some(Instant::now());
                }
                Err(e)
            }
        }
    }

    /// Return the exact JSON payload served by `GET /{camera_name}/ptz/info`.
    pub fn get_camera_info(&self, camera_name: &str) -> Result<Value, String> {
        let st = self.ensure_initialized(camera_name)?;
        let presets: Vec<&String> = st.presets.keys().collect();
        let profiles: Vec<Value> = st
            .profiles
            .iter()
            .map(|(name, token)| json!({ "name": name, "token": token }))
            .collect();
        Ok(json!({
            "name": camera_name,
            "features": st.features,
            "presets": presets,
            "profiles": profiles,
        }))
    }

    /// Handle an MQTT/WebSocket command published to `{camera_name}/ptz`.
    pub fn handle_command(&self, camera_name: &str, raw_cmd: &str) -> Result<(), String> {
        let cmd = raw_cmd.trim().to_ascii_lowercase();
        if cmd == "init" {
            let _ = self.ensure_initialized(camera_name)?;
            return Ok(());
        }
        let st = self.ensure_initialized(camera_name)?;
        let ptz_url = st
            .ptz_url
            .as_deref()
            .ok_or_else(|| "PTZ service not supported on camera".to_string())?;
        let tok = xml_escape(&st.profile_token);

        match cmd.as_str() {
            "move_left" => {
                let body = format!(
                    r#"<tptz:ContinuousMove><tptz:ProfileToken>{tok}</tptz:ProfileToken><tptz:Velocity><tt:PanTilt x="-0.5" y="0"/></tptz:Velocity></tptz:ContinuousMove>"#
                );
                st.send_authed(ptz_url, &body)?;
            }
            "move_right" => {
                let body = format!(
                    r#"<tptz:ContinuousMove><tptz:ProfileToken>{tok}</tptz:ProfileToken><tptz:Velocity><tt:PanTilt x="0.5" y="0"/></tptz:Velocity></tptz:ContinuousMove>"#
                );
                st.send_authed(ptz_url, &body)?;
            }
            "move_up" => {
                let body = format!(
                    r#"<tptz:ContinuousMove><tptz:ProfileToken>{tok}</tptz:ProfileToken><tptz:Velocity><tt:PanTilt x="0" y="0.5"/></tptz:Velocity></tptz:ContinuousMove>"#
                );
                st.send_authed(ptz_url, &body)?;
            }
            "move_down" => {
                let body = format!(
                    r#"<tptz:ContinuousMove><tptz:ProfileToken>{tok}</tptz:ProfileToken><tptz:Velocity><tt:PanTilt x="0" y="-0.5"/></tptz:Velocity></tptz:ContinuousMove>"#
                );
                st.send_authed(ptz_url, &body)?;
            }
            "zoom_in" => {
                let body = format!(
                    r#"<tptz:ContinuousMove><tptz:ProfileToken>{tok}</tptz:ProfileToken><tptz:Velocity><tt:Zoom x="0.5"/></tptz:Velocity></tptz:ContinuousMove>"#
                );
                st.send_authed(ptz_url, &body)?;
            }
            "zoom_out" => {
                let body = format!(
                    r#"<tptz:ContinuousMove><tptz:ProfileToken>{tok}</tptz:ProfileToken><tptz:Velocity><tt:Zoom x="-0.5"/></tptz:Velocity></tptz:ContinuousMove>"#
                );
                st.send_authed(ptz_url, &body)?;
            }
            "focus_in" | "focus_out" => {
                let (true, Some(img_url), Some(vs_tok)) = (
                    st.has_feature("focus"),
                    st.imaging_url.as_deref(),
                    st.video_source_token.as_deref(),
                ) else {
                    return Err("Continuous focus is not supported by the camera".to_string());
                };
                let speed = if cmd == "focus_in" { "0.5" } else { "-0.5" };
                let vs_esc = xml_escape(vs_tok);
                let body = format!(
                    r#"<timg:Move><timg:VideoSourceToken>{vs_esc}</timg:VideoSourceToken><timg:Focus><tt:Continuous><tt:Speed>{speed}</tt:Speed></tt:Continuous></timg:Focus></timg:Move>"#
                );
                st.send_authed(img_url, &body)?;
            }
            "stop" => {
                let body = format!(
                    r#"<tptz:Stop><tptz:ProfileToken>{tok}</tptz:ProfileToken><tptz:PanTilt>true</tptz:PanTilt><tptz:Zoom>true</tptz:Zoom></tptz:Stop>"#
                );
                let _ = st.send_authed(ptz_url, &body);
                if st.has_feature("focus")
                    && let (Some(img_url), Some(vs_tok)) =
                        (st.imaging_url.as_deref(), st.video_source_token.as_deref())
                {
                    let vs_esc = xml_escape(vs_tok);
                    let body = format!(
                        r#"<timg:Stop><timg:VideoSourceToken>{vs_esc}</timg:VideoSourceToken></timg:Stop>"#
                    );
                    let _ = st.send_authed(img_url, &body);
                }
            }
            other if other.starts_with("preset_") => {
                st.goto_preset(&other["preset_".len()..])?;
            }
            other if other.starts_with("move_relative_") => {
                let numbers: Result<Vec<f64>, _> = other["move_relative_".len()..]
                    .split('_')
                    .map(str::parse)
                    .collect();
                let (pan, tilt, zoom) = match numbers.as_deref() {
                    Ok([pan, tilt]) => (*pan, *tilt, 0.0),
                    Ok([pan, tilt, zoom]) => (*pan, *tilt, *zoom),
                    _ => return Err(format!("Invalid relative move '{raw_cmd}'")),
                };
                st.relative_move(pan, tilt, zoom)?;
            }
            _ => return Err(format!("Unknown PTZ command '{raw_cmd}'")),
        }

        Ok(())
    }
}

fn compute_camera_time_offset(device_url: &str) -> i64 {
    let env = soap_envelope("", "<tds:GetSystemDateAndTime/>");
    let Ok(xml) = soap_post(device_url, &env, Duration::from_secs(3)) else {
        return 0;
    };
    let utc_block = extract_all_blocks(&xml, "UTCDateTime")
        .into_iter()
        .next()
        .unwrap_or(xml);
    let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(s)) = (
        extract_tag_text(&utc_block, "Year").and_then(|v| v.parse::<i16>().ok()),
        extract_tag_text(&utc_block, "Month").and_then(|v| v.parse::<i8>().ok()),
        extract_tag_text(&utc_block, "Day").and_then(|v| v.parse::<i8>().ok()),
        extract_tag_text(&utc_block, "Hour").and_then(|v| v.parse::<i8>().ok()),
        extract_tag_text(&utc_block, "Minute").and_then(|v| v.parse::<i8>().ok()),
        extract_tag_text(&utc_block, "Second").and_then(|v| v.parse::<i8>().ok()),
    ) else {
        return 0;
    };
    let Ok(dt) = jiff::civil::DateTime::new(y, mo, d, h, mi, s, 0) else {
        return 0;
    };
    let Ok(cam_ts) = dt.to_zoned_datetime(jiff::tz::TimeZone::UTC) else {
        return 0;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    cam_ts.timestamp().as_second() - now
}

fn discover_xaddrs(
    device_url: &str,
    user: &str,
    pass: &str,
    encrypt: bool,
    offset: i64,
) -> Result<(String, Option<String>, Option<String>), String> {
    let hdr = build_wsse_header(user, pass, encrypt, offset);
    let env = soap_envelope(
        &hdr,
        "<tds:GetCapabilities><tds:Category>All</tds:Category></tds:GetCapabilities>",
    );
    let xml = soap_post(device_url, &env, Duration::from_secs(5))?;

    let media_url = extract_all_blocks(&xml, "Media")
        .first()
        .and_then(|b| extract_tag_text(b, "XAddr"))
        .unwrap_or_else(|| device_url.to_string());
    let ptz_url = extract_all_blocks(&xml, "PTZ")
        .first()
        .and_then(|b| extract_tag_text(b, "XAddr"));
    let imaging_url = extract_all_blocks(&xml, "Imaging")
        .first()
        .and_then(|b| extract_tag_text(b, "XAddr"));

    Ok((media_url, ptz_url, imaging_url))
}

type Range = (f64, f64);

/// The relative pan/tilt space whose units are the camera's field of view.
fn fov_space(options: &str) -> Option<(String, (Range, Range))> {
    extract_all_blocks(options, "RelativePanTiltTranslationSpace")
        .into_iter()
        .find_map(|space| {
            let uri =
                extract_tag_text(&space, "URI").filter(|u| u.contains("TranslationSpaceFov"))?;
            Some((
                uri,
                (axis_range(&space, "XRange")?, axis_range(&space, "YRange")?),
            ))
        })
}

fn axis_range(space: &str, axis: &str) -> Option<Range> {
    let block = extract_all_blocks(space, axis).into_iter().next()?;
    let limit = |name: &str| extract_tag_text(&block, name)?.parse::<f64>().ok();
    Some((limit("Min")?, limit("Max")?))
}

fn zoom_range(options: &str) -> Option<Range> {
    let space = extract_all_blocks(options, "AbsoluteZoomPositionSpace");
    axis_range(space.first()?, "XRange")
}

fn init_camera_onvif(cfg: &OnvifConfig) -> Result<CameraOnvifState, String> {
    let device_url = format!("http://{}:{}/onvif/device_service", cfg.host, cfg.port);
    let user = cfg.user.clone().unwrap_or_default();
    let pass = cfg.password.clone().unwrap_or_default();
    let mut encrypt = !cfg.tls_insecure;
    let time_offset = if cfg.ignore_time_mismatch {
        compute_camera_time_offset(&device_url)
    } else {
        0
    };

    let (media_url, ptz_url, imaging_url) =
        match discover_xaddrs(&device_url, &user, &pass, encrypt, time_offset) {
            Ok(x) => x,
            Err(_) if encrypt => {
                encrypt = false;
                discover_xaddrs(&device_url, &user, &pass, false, time_offset)?
            }
            Err(e) => return Err(e),
        };

    let mut state = CameraOnvifState {
        active: true,
        device_url,
        media_url: media_url.clone(),
        ptz_url: ptz_url.clone(),
        imaging_url: imaging_url.clone(),
        username: user,
        password: pass,
        encrypt,
        time_offset,
        profile_token: String::new(),
        video_source_token: None,
        features: Vec::new(),
        presets: BTreeMap::new(),
        profiles: Vec::new(),
        fov_range: None,
        fov_space_uri: None,
        zoom_range: None,
        init_failures: 0,
        last_failure: None,
    };

    let profiles_xml = state.send_authed(&media_url, "<trt:GetProfiles/>")?;
    let mut chosen_token: Option<String> = None;
    let mut has_pt = false;
    let mut has_zoom = false;
    let mut has_rel = false;
    let mut has_rel_zoom = false;
    let mut ptz_config_token = None;
    for block in extract_all_blocks(&profiles_xml, "Profiles") {
        let Some(tok) = extract_attr(&block, "token") else {
            continue;
        };
        let name = extract_tag_text(&block, "Name").unwrap_or_else(|| tok.clone());
        state.profiles.push((name.clone(), tok.clone()));

        let is_selected = match cfg.profile.as_deref() {
            Some(wanted) => wanted == tok || wanted == name,
            None => chosen_token.is_none(),
        };
        if is_selected {
            chosen_token = Some(tok);
            if block.contains("ContinuousPanTiltVelocitySpace") {
                has_pt = true;
            }
            if block.contains("ContinuousZoomVelocitySpace") {
                has_zoom = true;
            }
            if block.contains("RelativePanTiltTranslationSpace") {
                has_rel = true;
            }
            has_rel_zoom = block.contains("DefaultRelativeZoomTranslationSpace");
            ptz_config_token = extract_all_blocks(&block, "PTZConfiguration")
                .first()
                .and_then(|c| extract_attr(c, "token"));
            state.video_source_token = extract_all_blocks(&block, "VideoSourceConfiguration")
                .first()
                .and_then(|c| extract_tag_text(c, "SourceToken"));
        }
    }

    state.profile_token = chosen_token
        .or_else(|| state.profiles.first().map(|(_, t)| t.clone()))
        .ok_or_else(|| "No ONVIF media profiles found".to_string())?;

    if has_pt {
        state.features.push("pt".to_string());
    }
    if has_zoom {
        state.features.push("zoom".to_string());
    }
    if has_rel {
        state.features.push("pt-r".to_string());
    }
    if has_rel_zoom {
        state.features.push("zoom-r".to_string());
    }

    if let (Some(url), Some(source)) = (&imaging_url, &state.video_source_token) {
        let source = xml_escape(source);
        let body = format!(
            "<timg:GetImagingSettings><timg:VideoSourceToken>{source}</timg:VideoSourceToken></timg:GetImagingSettings>"
        );
        if state
            .send_authed(url, &body)
            .is_ok_and(|xml| !extract_all_blocks(&xml, "Focus").is_empty())
        {
            state.features.push("focus".to_string());
        }
    }

    if let (true, Some(url), Some(config)) = (has_rel, &ptz_url, &ptz_config_token) {
        let config = xml_escape(config);
        let options = state.send_authed(
            url,
            &format!("<tptz:GetConfigurationOptions><tptz:ConfigurationToken>{config}</tptz:ConfigurationToken></tptz:GetConfigurationOptions>"),
        );
        let profile = xml_escape(&state.profile_token);
        let options = options.unwrap_or_default();
        let reports_position = || {
            let body = format!(
                "<tptz:GetStatus><tptz:ProfileToken>{profile}</tptz:ProfileToken></tptz:GetStatus>"
            );
            state
                .send_authed(url, &body)
                .is_ok_and(|xml| !extract_all_blocks(&xml, "Position").is_empty())
        };
        if let Some((uri, range)) = fov_space(&options)
            && reports_position()
        {
            state.zoom_range = zoom_range(&options);
            state.fov_space_uri = Some(uri);
            state.fov_range = Some(range);
            state.features.push("pt-r-fov".to_string());
        }
    }

    if let Some(ref p_url) = ptz_url {
        let tok_esc = xml_escape(&state.profile_token);
        if let Ok(pxml) = state.send_authed(
            p_url,
            &format!("<tptz:GetPresets><tptz:ProfileToken>{tok_esc}</tptz:ProfileToken></tptz:GetPresets>"),
        ) {
            for pblock in extract_all_blocks(&pxml, "Preset") {
                if let Some(ptok) = extract_attr(&pblock, "token") {
                    let pname = extract_tag_text(&pblock, "Name")
                        .unwrap_or_else(|| format!("preset {ptok}"))
                        .to_ascii_lowercase();
                    state.presets.insert(pname, ptok);
                }
            }
        }
    }

    Ok(state)
}

/// Probe an ONVIF camera for `GET /onvif/probe`.
pub fn probe_onvif_camera(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
) -> Result<Value, String> {
    if host.trim().is_empty() {
        return Err("Host is required".to_string());
    }
    let device_url = format!("http://{}:{}/onvif/device_service", host.trim(), port);
    let mut encrypt = true;
    let info_xml = {
        let hdr = build_wsse_header(username, password, true, 0);
        match soap_post(
            &device_url,
            &soap_envelope(&hdr, "<tds:GetDeviceInformation/>"),
            Duration::from_secs(5),
        ) {
            Ok(xml) => xml,
            Err(_) => {
                encrypt = false;
                let hdr2 = build_wsse_header(username, password, false, 0);
                soap_post(
                    &device_url,
                    &soap_envelope(&hdr2, "<tds:GetDeviceInformation/>"),
                    Duration::from_secs(5),
                )?
            }
        }
    };

    let manufacturer = extract_tag_text(&info_xml, "Manufacturer").unwrap_or_default();
    let model = extract_tag_text(&info_xml, "Model").unwrap_or_default();
    let firmware = extract_tag_text(&info_xml, "FirmwareVersion").unwrap_or_default();

    let (media_url, ptz_url, _) = discover_xaddrs(&device_url, username, password, encrypt, 0)?;
    let hdr = build_wsse_header(username, password, encrypt, 0);
    let profiles_xml = soap_post(
        &media_url,
        &soap_envelope(&hdr, "<trt:GetProfiles/>"),
        Duration::from_secs(5),
    )
    .unwrap_or_default();

    let mut profile_tokens = Vec::new();
    let mut rtsp_candidates = Vec::new();
    for block in extract_all_blocks(&profiles_xml, "Profiles") {
        if let Some(tok) = extract_attr(&block, "token") {
            profile_tokens.push(tok.clone());
            let hdr_u = build_wsse_header(username, password, encrypt, 0);
            let tok_esc = xml_escape(&tok);
            let body = format!(
                r#"<trt:GetStreamUri><trt:StreamSetup><tt:Stream>RTP-Unicast</tt:Stream><tt:Transport><tt:Protocol>RTSP</tt:Protocol></tt:Transport></trt:StreamSetup><trt:ProfileToken>{tok_esc}</trt:ProfileToken></trt:GetStreamUri>"#
            );
            if let Ok(uxml) = soap_post(
                &media_url,
                &soap_envelope(&hdr_u, &body),
                Duration::from_secs(5),
            ) && let Some(mut uri) = extract_tag_text(&uxml, "Uri")
            {
                if !username.is_empty() && uri.starts_with("rtsp://") && !uri.contains('@') {
                    uri = uri.replacen("rtsp://", &format!("rtsp://{username}:{password}@"), 1);
                }
                rtsp_candidates.push(json!({
                    "source": "onvif",
                    "profile_token": tok,
                    "uri": uri,
                }));
            }
        }
    }

    let mut presets_count = 0usize;
    let mut pan_tilt_supported = false;
    if let Some(ref p_url) = ptz_url {
        let hdr_n = build_wsse_header(username, password, encrypt, 0);
        if let Ok(nxml) = soap_post(
            p_url,
            &soap_envelope(&hdr_n, "<tptz:GetNodes/>"),
            Duration::from_secs(5),
        ) {
            pan_tilt_supported = nxml.contains("ContinuousPanTiltVelocitySpace");
        }
        if let Some(first_tok) = profile_tokens.first() {
            let hdr_p = build_wsse_header(username, password, encrypt, 0);
            let body = format!(
                "<tptz:GetPresets><tptz:ProfileToken>{}</tptz:ProfileToken></tptz:GetPresets>",
                xml_escape(first_tok)
            );
            if let Ok(pxml) =
                soap_post(p_url, &soap_envelope(&hdr_p, &body), Duration::from_secs(5))
            {
                presets_count = extract_all_blocks(&pxml, "Preset").len();
            }
        }
    }

    Ok(json!({
        "success": true,
        "host": host,
        "port": port,
        "manufacturer": manufacturer,
        "model": model,
        "firmware_version": firmware,
        "profiles_count": profile_tokens.len(),
        "ptz_supported": ptz_url.is_some(),
        "pan_tilt_supported": pan_tilt_supported,
        "presets_count": presets_count,
        "autotrack_supported": ptz_url.is_some() && pan_tilt_supported,
        "rtsp_candidates": rtsp_candidates,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_tells_whether_the_camera_moves_and_how_far_it_is_zoomed() {
        let status = |pan_tilt: &str, zoom: &str| {
            format!(
                r#"<tptz:PTZStatus><tt:Position><tt:PanTilt x="0.1" y="0"/><tt:Zoom x="0.75" space="s"/></tt:Position><tt:MoveStatus><tt:PanTilt>{pan_tilt}</tt:PanTilt><tt:Zoom>{zoom}</tt:Zoom></tt:MoveStatus></tptz:PTZStatus>"#
            )
        };
        let range = Some((0.5, 1.0));
        let idle = parse_status(&status("IDLE", "IDLE"), range).unwrap();
        assert_eq!((idle.moving, idle.zoom), (false, Some(0.5)));
        assert!(
            parse_status(&status("MOVING", "IDLE"), range)
                .unwrap()
                .moving
        );
        assert!(
            parse_status(&status("IDLE", "MOVING"), None)
                .unwrap()
                .moving
        );
        let plain = "<tt:MoveStatus>IDLE</tt:MoveStatus>";
        assert!(!parse_status(plain, None).unwrap().moving);
        assert_eq!(parse_status("<tptz:PTZStatus/>", None), None);
    }

    #[test]
    fn the_fov_space_is_picked_from_the_options() {
        let space = |uri: &str, max: &str| {
            format!(
                "<tt:RelativePanTiltTranslationSpace><tt:URI>http://x/{uri}</tt:URI><tt:XRange><tt:Min>-1</tt:Min><tt:Max>{max}</tt:Max></tt:XRange><tt:YRange><tt:Min>-1</tt:Min><tt:Max>1</tt:Max></tt:YRange></tt:RelativePanTiltTranslationSpace>"
            )
        };
        let generic = space("TranslationGenericSpace", "9");
        assert_eq!(fov_space(&generic), None);
        assert_eq!(
            fov_space(&(generic + &space("TranslationSpaceFov", "0.5"))),
            Some((
                "http://x/TranslationSpaceFov".to_string(),
                ((-1.0, 0.5), (-1.0, 1.0))
            ))
        );
    }

    #[test]
    fn wsse_header_generates_digest_and_text_variants() {
        let digest = build_wsse_header("admin", "secret", true, 0);
        assert!(digest.contains("#PasswordDigest"));
        assert!(digest.contains("<wsse:Nonce"));
        assert!(digest.contains("<wsu:Created>"));

        let text = build_wsse_header("admin", "s<e>&c", false, 0);
        assert!(text.contains("#PasswordText"));
        assert!(text.contains("s&lt;e&gt;&amp;c"));
    }
}
