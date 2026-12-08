//! Loading, checking and saving config.json.
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::ptz::PORT;

pub const EXAMPLE: &str = include_str!("../config.example.json");

#[derive(Debug, PartialEq)]
pub struct CameraConfig {
    pub name: String,
    pub ip: Ipv4Addr,
    pub port: u16,
    pub xc: bool,
    pub user: String,
    pub password: String,
}

/// One camera as typed into the window; text until it is checked.
#[derive(Default, Clone)]
pub struct Form {
    pub name: String,
    pub xc: bool,
    pub ip: String,
    /// Empty means the protocol's usual port.
    pub port: String,
    pub user: String,
    pub password: String,
}

pub fn default_port(xc: bool) -> u16 {
    if xc { 80 } else { PORT }
}

impl From<&CameraConfig> for Form {
    fn from(c: &CameraConfig) -> Self {
        Form {
            name: c.name.clone(),
            xc: c.xc,
            ip: c.ip.to_string(),
            port: if c.port == default_port(c.xc) { String::new() } else { c.port.to_string() },
            user: c.user.clone(),
            password: c.password.clone(),
        }
    }
}

/// %APPDATA%\PTZController\config.json: the same file however the app is started, and
/// rebuilding the program never deletes it.
pub fn path() -> PathBuf {
    match std::env::var_os("APPDATA") {
        Some(folder) => Path::new(&folder).join("PTZController").join("config.json"),
        None => "config.json".into(),
    }
}

pub fn parse(text: &str) -> Result<(Vec<CameraConfig>, Value), String> {
    let config: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let entries = config["cameras"].as_array().filter(|list| !list.is_empty());
    let mut cameras = Vec::new();
    for entry in entries.ok_or("no cameras listed")? {
        let text = |key: &str| entry[key].as_str().unwrap_or("").to_string();
        let name = text("name");
        if name.trim().is_empty() {
            return Err("a camera has no name".into());
        }
        let xc = match entry["protocol"].as_str().unwrap_or("visca") {
            "xc" => true,
            "visca" => false,
            other => return Err(format!("{name}: protocol must be visca or xc, not {other:?}")),
        };
        let ip = text("ip").trim().parse().map_err(|_| format!("{name}: bad or missing IP"))?;
        let port = match &entry["port"] {
            Value::Null => default_port(xc),
            value => value
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
                .filter(|&port| port > 0)
                .ok_or(format!("{name}: bad port"))?,
        };
        cameras.push(CameraConfig {
            ip,
            port,
            xc,
            user: text("user"),
            password: text("password"),
            name,
        });
    }
    Ok((cameras, config["joystick"].clone()))
}

fn to_json(forms: &[Form], joystick: &Value) -> Result<String, String> {
    let mut cameras = Vec::new();
    for form in forms {
        let mut camera = json!({
            "name": form.name.trim(),
            "protocol": if form.xc { "xc" } else { "visca" },
            "ip": form.ip.trim(),
        });
        if !form.port.trim().is_empty() {
            let port: u16 =
                form.port.trim().parse().map_err(|_| format!("{}: bad port", form.name))?;
            camera["port"] = port.into();
        }
        if form.xc {
            camera["user"] = form.user.as_str().into();
            camera["password"] = form.password.as_str().into();
        }
        cameras.push(camera);
    }
    let mut config = json!({ "cameras": cameras });
    if !joystick.is_null() {
        config["joystick"] = joystick.clone(); // hand-written mapping: keep it
    }
    serde_json::to_string_pretty(&config).map_err(|error| error.to_string())
}

/// Checks the forms and writes them; nothing is written if any camera is invalid.
pub fn save(path: &Path, forms: &[Form], joystick: &Value) -> Result<Vec<CameraConfig>, String> {
    let text = to_json(forms, joystick)?;
    let (cameras, _) = parse(&text)?;
    write(path, &text)?;
    Ok(cameras)
}

pub fn write(path: &Path, text: &str) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        if let Some(folder) = path.parent().filter(|folder| !folder.as_os_str().is_empty()) {
            std::fs::create_dir_all(folder)?;
        }
        let temporary = path.with_extension("tmp"); // a crash mid-write keeps the old file
        std::fs::write(&temporary, text)?;
        std::fs::rename(&temporary, path)
    };
    write().map_err(|error| format!("could not save: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_is_valid_and_bad_configs_are_rejected() {
        assert!(!parse(EXAMPLE).unwrap().0.is_empty());
        for bad in [
            "{}",
            r#"{"cameras": []}"#,
            r#"{"cameras": [{"name": "a", "ip": "nope"}]}"#,
            r#"{"cameras": [{"name": "a", "ip": "1.2.3.4", "protocol": "ndi"}]}"#,
            r#"{"cameras": [{"name": "a", "ip": "1.2.3.4", "port": 70000}]}"#,
            r#"{"cameras": [{"name": "a", "ip": "1.2.3.4", "port": 0}]}"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn saved_settings_load_back_and_bad_ones_do_not_overwrite() {
        let folder = std::env::temp_dir().join(format!("ptz-test-{}", std::process::id()));
        let path = folder.join("config.json");
        let (cameras, _) = parse(EXAMPLE).unwrap();
        let mut forms: Vec<Form> = cameras.iter().map(Form::from).collect();
        forms[1].port = "8080".into();
        forms[1].password = "p\"w".into();
        let joystick = json!({ "zoom": 2 });

        let saved = save(&path, &forms, &joystick).unwrap();
        let (loaded, mapping) = parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(loaded, saved);
        assert_eq!((loaded[1].port, loaded[1].password.as_str()), (8080, "p\"w"));
        assert_eq!(mapping, joystick);

        forms[0].ip = "not an ip".into();
        assert!(save(&path, &forms, &joystick).is_err());
        assert_eq!(parse(&std::fs::read_to_string(&path).unwrap()).unwrap().0, saved);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
