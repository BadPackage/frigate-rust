//! `FRIGATE_*` substitution sources and the variables a config may export.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::Value;

const EXEC_OVERRIDE: &str = "GO2RTC_ALLOW_ARBITRARY_EXEC";

const EXPORTABLE: &[(&str, &str)] = &[
    ("LIBVA_DRIVER_NAME", r"^[A-Za-z0-9_]+$"),
    ("SHM_MAX_FRAMES", r"^[0-9]+$"),
    ("USE_FP16", r"^[A-Za-z0-9_]+$"),
    ("HF_HUB_OFFLINE", r"^[A-Za-z0-9_]+$"),
    ("HSA_OVERRIDE_GFX_VERSION", r"^[0-9.]+$"),
    ("HF_ENDPOINT", r"^https?://\S+$"),
    ("GITHUB_ENDPOINT", r"^https?://\S+$"),
    ("GITHUB_RAW_ENDPOINT", r"^https?://\S+$"),
];

fn credentials_dir() -> PathBuf {
    std::env::var_os("CREDENTIALS_DIRECTORY")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/secrets"))
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some(String::new()),
        Value::String(s) => Some(s.clone()),
        Value::Bool(_) | Value::Number(_) => Some(value.to_string()),
        Value::Array(_) | Value::Object(_) => None,
    }
}

fn config_block(config: &Value) -> BTreeMap<String, String> {
    config
        .get("environment_vars")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), scalar(v)?)))
        .collect()
}

fn secrets_file(dir: &Path) -> Result<BTreeMap<String, String>, String> {
    let Some(path) = ["secrets.yaml", "secrets.yml"]
        .iter()
        .map(|n| dir.join(n))
        .find(|p| p.is_file())
    else {
        return Ok(BTreeMap::new());
    };
    let shown = path.display();
    let raw = std::fs::read_to_string(&path).map_err(|e| format!("Unable to read {shown}: {e}"))?;
    if raw.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    // the parser's message can quote a secret
    let parsed: Value =
        serde_saphyr::from_str(&raw).map_err(|_| format!("{shown} is not valid YAML"))?;
    let map = match parsed {
        Value::Null => return Ok(BTreeMap::new()),
        Value::Object(map) => map,
        _ => return Err(format!("{shown} must be a flat map of names to values")),
    };
    let mut out = BTreeMap::new();
    for (name, value) in map {
        let value = scalar(&value)
            .ok_or_else(|| format!("{shown} value for {name} must be a single value"))?;
        if name.starts_with("FRIGATE_") {
            out.insert(name, value);
        }
    }
    Ok(out)
}

fn mounted_secrets(dir: &Path) -> BTreeMap<String, String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return BTreeMap::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if !name.starts_with("FRIGATE_") {
                return None;
            }
            let value = std::fs::read_to_string(e.path()).ok()?;
            Some((name, value.trim().to_string()))
        })
        .collect()
}

fn collect(
    config: &Value,
    config_dir: &Path,
    environment: impl Iterator<Item = (String, String)>,
    credentials: &Path,
) -> Result<HashMap<String, String>, String> {
    let prefixed = |(k, _): &(String, String)| k.starts_with("FRIGATE_");
    let mut vars: HashMap<String, String> =
        config_block(config).into_iter().filter(prefixed).collect();
    vars.extend(secrets_file(config_dir)?);
    vars.extend(environment.filter(prefixed));
    vars.extend(mounted_secrets(credentials));
    Ok(vars)
}

/// `FRIGATE_*` values, lowest priority first: the config's `environment_vars`,
/// `secrets.yaml`, the container environment and mounted secrets.
pub fn load_frigate_vars(config: &Value) -> Result<HashMap<String, String>, String> {
    let config_dir = std::env::var_os("CONFIG_FILE")
        .filter(|v| !v.is_empty())
        .and_then(|f| PathBuf::from(f).parent().map(Path::to_path_buf))
        .unwrap_or_else(crate::config_dir_from_env);
    let environment = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
    collect(config, &config_dir, environment, &credentials_dir())
}

/// Replace `{FRIGATE_*}` placeholders; `{{` and `}}` are literal braces.
pub fn substitute_frigate_vars(
    text: &str,
    vars: &HashMap<String, String>,
) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(['{', '}']) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if rest.starts_with("{{") || rest.starts_with("}}") {
            out.push_str(&rest[..1]);
            rest = &rest[2..];
        } else if rest.starts_with("{FRIGATE_") {
            let end = rest[1..]
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .map(|i| i + 1)
                .filter(|&i| rest[i..].starts_with('}'))
                .ok_or("Malformed {FRIGATE_} placeholder")?;
            let name = &rest[1..end];
            out.push_str(vars.get(name).ok_or_else(|| {
                format!(
                    "{name} is not defined in the environment, secrets.yaml, or the environment_vars config"
                )
            })?);
            rest = &rest[end + 1..];
        } else {
            out.push_str(&rest[..1]);
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    Ok(out)
}

pub(crate) fn substitute_value(
    value: &mut Value,
    vars: &HashMap<String, String>,
) -> Result<(), String> {
    match value {
        Value::String(s) if s.contains("{FRIGATE_") => *s = substitute_frigate_vars(s, vars)?,
        Value::Array(items) => {
            for item in items {
                substitute_value(item, vars)?;
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                substitute_value(item, vars).map_err(|e| format!("{key}: {e}"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn exportable(config: &Value) -> Vec<(String, String)> {
    config_block(config)
        .into_iter()
        .filter(|(name, value)| {
            if name == "FRIGATE_JWT_SECRET" {
                return !value.contains('\0');
            }
            EXPORTABLE.iter().any(|(allowed, pattern)| {
                name == allowed && Regex::new(pattern).is_ok_and(|re| re.is_match(value))
            })
        })
        .collect()
}

/// The `environment_vars` that services need in their process environment.
/// A name the container already sets is left alone.
pub fn exported_environment(config_file: &Path) -> Vec<(String, String)> {
    let Ok(raw) = std::fs::read_to_string(config_file) else {
        return Vec::new();
    };
    let Ok(config) = serde_saphyr::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    exportable(&config)
        .into_iter()
        .filter(|(name, _)| std::env::var_os(name).is_none_or(|v| v.is_empty()))
        .collect()
}

/// Whether `exec:`, `echo:` and `expr:` sources may run. Only the container
/// environment, a mounted secret or the Home Assistant options can allow them.
pub fn arbitrary_exec_allowed() -> bool {
    let raw = std::env::var(EXEC_OVERRIDE)
        .ok()
        .or_else(|| std::fs::read_to_string(Path::new("/run/secrets").join(EXEC_OVERRIDE)).ok())
        .or_else(|| {
            let options = std::fs::read_to_string("/data/options.json").ok()?;
            let options: Value = serde_json::from_str(&options).ok()?;
            scalar(options.get("go2rtc_allow_arbitrary_exec")?)
        });
    raw.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
}

/// Sources that run a command from the config.
pub fn is_exec_source(source: &str) -> bool {
    let source = source.trim_start().to_ascii_lowercase();
    ["exec:", "echo:", "expr:"]
        .iter()
        .any(|scheme| source.starts_with(scheme))
}

fn is_safe_ffmpeg_source(source: &str) -> bool {
    if source.contains(['\'', '"']) || source.contains(char::is_whitespace) {
        return false;
    }
    let name = Regex::new(r"^([A-Za-z0-9_]*|[A-Za-z0-9_]+/[0-9]{1,6})$").expect("valid regex");
    let number = Regex::new(r"^-?[0-9]+[kKmM]?$").expect("valid regex");
    source.split('#').skip(1).all(|param| {
        let (key, value) = match param.split_once('=') {
            Some((key, value)) => (key, Some(value)),
            None => (param, None),
        };
        let value_or_empty = value.unwrap_or("");
        match key {
            "video" | "audio" | "hardware" => name.is_match(value_or_empty),
            "width" | "height" | "rotate" | "bitrate" | "timeout" => {
                number.is_match(value_or_empty)
            }
            "async" => value.is_none(),
            _ => false,
        }
    })
}

/// Sources the API may not add unless arbitrary exec is allowed.
pub fn is_restricted_api_source(source: &str) -> bool {
    let trimmed = source.trim();
    let restricted = is_exec_source(trimmed)
        || trimmed.contains("${")
        || (trimmed.to_ascii_lowercase().starts_with("ffmpeg:") && !is_safe_ffmpeg_source(trimmed));
    restricted && !arbitrary_exec_allowed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sources_apply_in_documented_order() {
        let root = std::env::temp_dir().join(format!("frigate-vars-{}", std::process::id()));
        let creds = root.join("creds");
        std::fs::create_dir_all(&creds).unwrap();
        std::fs::write(
            root.join("secrets.yaml"),
            "FRIGATE_B: file\nFRIGATE_C: file\nFRIGATE_D: file\nFRIGATE_PORT: 1883\nOTHER: x\n",
        )
        .unwrap();
        std::fs::write(creds.join("FRIGATE_D"), "mounted\n").unwrap();
        let config = json!({"environment_vars": {
            "FRIGATE_A": "config", "FRIGATE_B": "config", "FRIGATE_C": "config", "FRIGATE_D": "config"
        }});
        let env = [("FRIGATE_C", "env"), ("FRIGATE_D", "env"), ("PATH", "x")]
            .map(|(k, v)| (k.to_string(), v.to_string()));
        let vars = collect(&config, &root, env.into_iter(), &creds).unwrap();
        assert_eq!(vars["FRIGATE_A"], "config");
        assert_eq!(vars["FRIGATE_B"], "file");
        assert_eq!(vars["FRIGATE_C"], "env");
        assert_eq!(vars["FRIGATE_D"], "mounted");
        assert_eq!(vars["FRIGATE_PORT"], "1883");
        assert!(!vars.contains_key("OTHER") && !vars.contains_key("PATH"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn placeholders_resolve_or_fail_by_name() {
        let vars = HashMap::from([("FRIGATE_PW".to_string(), "s3cret".to_string())]);
        let sub = |t: &str| substitute_frigate_vars(t, &vars);
        assert_eq!(sub("rtsp://u:{FRIGATE_PW}@h").unwrap(), "rtsp://u:s3cret@h");
        assert_eq!(
            sub("{{FRIGATE_PW}} %{localtime}").unwrap(),
            "{FRIGATE_PW} %{localtime}"
        );
        assert!(sub("{FRIGATE_NOPE}").unwrap_err().contains("FRIGATE_NOPE"));
        assert!(sub("{FRIGATE_PW:x}").is_err());
        assert!(sub("{FRIGATE_PW").is_err());
    }

    #[test]
    fn only_listed_variables_are_exported() {
        let config = json!({"environment_vars": {
            "LIBVA_DRIVER_NAME": "radeonsi",
            "SHM_MAX_FRAMES": 50,
            "HF_ENDPOINT": "file:///etc",
            "LD_PRELOAD": "/tmp/x.so",
            "GO2RTC_ALLOW_ARBITRARY_EXEC": "true",
            "FRIGATE_JWT_SECRET": "abc",
            "FRIGATE_RUN_AS_ROOT": "true"
        }});
        let names: Vec<_> = exportable(&config).into_iter().map(|(k, _)| k).collect();
        assert_eq!(
            names,
            ["FRIGATE_JWT_SECRET", "LIBVA_DRIVER_NAME", "SHM_MAX_FRAMES"]
        );
    }

    #[test]
    fn ffmpeg_sources_allow_only_known_options() {
        assert!(is_safe_ffmpeg_source(
            "ffmpeg:rtsp://cam/s#video=h264#audio=opus/16000#hardware"
        ));
        assert!(is_safe_ffmpeg_source("ffmpeg:front#width=1280#async"));
        assert!(!is_safe_ffmpeg_source("ffmpeg:front#raw=-f null"));
        assert!(!is_safe_ffmpeg_source("ffmpeg:front#input=exec"));
        assert!(
            is_exec_source(" EXEC:sh") && is_exec_source("echo:x") && !is_exec_source("rtsp://x")
        );
    }
}
