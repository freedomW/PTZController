//! Game controller -> Sony BRC-X1000 (VISCA over IP) and Canon CR-N700 (XC protocol).
mod ptz;

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use sdl2::controller::{Axis, Button, GameController};
use sdl2::event::Event;
use sdl2::joystick::{HatState, Joystick};
use serde_json::Value;

use ptz::{App, Camera, Input, PORT, Visca, Xc};

// For controllers SDL does not recognise; override with "joystick" in config.json.
const RAW_AXES: [(&str, u32); 3] = [("pan", 0), ("tilt", 1), ("zoom", 3)];
const RAW_BUTTONS: [(&str, u32); 9] = [
    ("a", 0), ("b", 1), ("x", 2), ("y", 3), ("prev", 4),
    ("next", 5), ("save", 6), ("af", 7), ("home", 8),
];

enum Pad {
    Standard(GameController),
    Raw(Joystick),
}

impl Pad {
    fn attached(&self) -> bool {
        match self {
            Pad::Standard(pad) => pad.attached(),
            Pad::Raw(joystick) => joystick.attached(),
        }
    }

    fn read(&self, mapping: &Value) -> Input {
        match self {
            Pad::Standard(pad) => read_standard(pad),
            Pad::Raw(joystick) => read_raw(joystick, mapping),
        }
    }
}

/// Any pad SDL knows (Xbox, PlayStation, Switch Pro, Logitech...), in Xbox layout.
fn read_standard(pad: &GameController) -> Input {
    let axis = |code| pad.axis(code) as f32 / 32767.0;
    let buttons = [
        ("a", Button::A), ("b", Button::B), ("x", Button::X), ("y", Button::Y),
        ("prev", Button::LeftShoulder), ("next", Button::RightShoulder),
        ("save", Button::Back), ("af", Button::Start), ("home", Button::LeftStick),
        ("faster", Button::DPadUp), ("slower", Button::DPadDown),
    ];
    Input {
        pan: axis(Axis::LeftX),
        tilt: -axis(Axis::LeftY),
        zoom: -axis(Axis::RightY),
        focus: axis(Axis::TriggerRight) - axis(Axis::TriggerLeft),
        buttons: buttons.into_iter().filter(|b| pad.button(b.1)).map(|b| b.0).collect(),
    }
}

fn read_raw(joystick: &Joystick, mapping: &Value) -> Input {
    let index = |name: &str, default: u32| {
        mapping[name].as_u64().map_or(default, |value| value as u32)
    };
    let [pan, tilt, zoom] = RAW_AXES.map(|(name, default)| {
        joystick.axis(index(name, default)).map_or(0.0, |value| value as f32 / 32767.0)
    });
    let mut buttons: HashSet<&str> = RAW_BUTTONS
        .into_iter()
        .filter(|&(name, default)| joystick.button(index(name, default)).unwrap_or(false))
        .map(|(name, _)| name)
        .collect();
    match joystick.hat(0) {
        Ok(HatState::Up) => buttons.insert("faster"),
        Ok(HatState::Down) => buttons.insert("slower"),
        _ => false,
    };
    Input { pan, tilt: -tilt, zoom: -zoom, focus: 0.0, buttons }
}

/// config.json next to the exe, else in the current folder.
fn config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("config.json")))
        .filter(|path| path.exists())
        .unwrap_or_else(|| "config.json".into())
}

struct CameraConfig {
    name: String,
    ip: Ipv4Addr,
    port: u16,
    xc: bool,
    user: String,
    password: String,
}

fn parse_config(text: &str) -> Result<(Vec<CameraConfig>, Value), String> {
    let config: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let entries = config["cameras"].as_array().filter(|list| !list.is_empty());
    let mut cameras = Vec::new();
    for entry in entries.ok_or("no cameras listed")? {
        let text = |key: &str| entry[key].as_str().unwrap_or("").to_string();
        let name = text("name");
        if name.is_empty() {
            return Err("a camera has no name".into());
        }
        let xc = match entry["protocol"].as_str().unwrap_or("visca") {
            "xc" => true,
            "visca" => false,
            other => return Err(format!("{name}: protocol must be visca or xc, not {other:?}")),
        };
        let ip = text("ip").parse().map_err(|_| format!("{name}: bad or missing ip"))?;
        let default_port = if xc { 80 } else { PORT };
        let port = match &entry["port"] {
            Value::Null => default_port,
            value => value
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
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

fn drain_replies(socket: &UdpSocket, visca: &[(IpAddr, String)], seen: &mut HashSet<IpAddr>) {
    let mut data = [0u8; 64];
    // any error (nothing waiting, or Windows reporting an unreachable camera) ends the drain
    while let Ok((length, from)) = socket.recv_from(&mut data) {
        let Some((ip, name)) = visca.iter().find(|(ip, _)| *ip == from.ip()) else {
            continue;
        };
        if seen.insert(*ip) {
            println!("{name} is responding");
        }
        if length > 10 && data[9] & 0xF0 == 0x60 {
            eprintln!("{name} rejected a command: {:02x?}", &data[8..length]);
        }
    }
}

fn run() -> Result<(), String> {
    let path = config_path();
    let (configs, mapping) = std::fs::read_to_string(&path)
        .map_err(|error| error.to_string())
        .and_then(|text| parse_config(&text))
        .map_err(|error| format!("Problem in {}: {error}", path.display()))?;

    let socket = UdpSocket::bind(("0.0.0.0", PORT))
        .or_else(|_| {
            println!("Port {PORT} is busy (another PTZ program?); using a random port");
            UdpSocket::bind(("0.0.0.0", 0))
        })
        .map_err(|error| error.to_string())?;
    socket.set_nonblocking(true).map_err(|error| error.to_string())?;
    let socket = Arc::new(socket);

    sdl2::hint::set("SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS", "1"); // keep working unfocused
    let sdl = sdl2::init()?;
    let joysticks = sdl.joystick()?;
    let controllers = sdl.game_controller()?;
    let mut events = sdl.event_pump()?;

    let mut visca = Vec::new();
    let cameras = configs
        .iter()
        .map(|c| -> Box<dyn Camera> {
            if c.xc {
                let ip = c.ip.to_string();
                Box::new(Xc::new(&c.name, &ip, c.port, &c.user, &c.password))
            } else {
                visca.push((IpAddr::V4(c.ip), c.name.clone()));
                let addr = SocketAddr::new(c.ip.into(), c.port);
                Box::new(Visca::new(socket.clone(), &c.name, addr))
            }
        })
        .collect();
    let mut app = App::new(cameras);

    let mut pad: Option<Pad> = None;
    let mut seen = HashSet::new();
    println!("Controlling {}. Ctrl+C to quit.", app.camera().name());
    'running: loop {
        for event in events.poll_iter() {
            match event {
                Event::Quit { .. } => break 'running,
                Event::JoyButtonDown { button_idx, .. } if matches!(pad, Some(Pad::Raw(_))) => {
                    println!("joystick button {button_idx}");
                }
                _ => {}
            }
        }
        if pad.as_ref().is_some_and(|pad| !pad.attached()) {
            app.stop();
            pad = None;
            println!("Controller unplugged");
        }
        if pad.is_none() && joysticks.num_joysticks().unwrap_or(0) > 0 {
            let opened = if controllers.is_game_controller(0) {
                controllers.open(0).map(Pad::Standard).map_err(|e| e.to_string())
            } else {
                joysticks.open(0).map(Pad::Raw).map_err(|e| e.to_string())
            };
            match opened {
                Ok(Pad::Standard(found)) => {
                    println!("Using {}", found.name());
                    pad = Some(Pad::Standard(found));
                }
                Ok(Pad::Raw(found)) => {
                    println!("Using {} (generic mapping)", found.name());
                    pad = Some(Pad::Raw(found));
                }
                Err(error) => eprintln!("Cannot open controller: {error}"),
            }
        }
        let input = pad.as_ref().map_or_else(Input::default, |pad| pad.read(&mapping));
        app.tick(&input);
        drain_replies(&socket, &visca, &mut seen);
        std::thread::sleep(Duration::from_millis(50)); // 20 Hz: faster floods the camera
    }
    app.stop();
    for camera in &mut app.cameras {
        camera.close();
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_config_is_valid_and_bad_ones_are_rejected() {
        let (cameras, _) = parse_config(include_str!("../config.example.json")).unwrap();
        assert!(!cameras.is_empty());
        for bad in [
            "{}",
            r#"{"cameras": []}"#,
            r#"{"cameras": [{"name": "a", "ip": "nope"}]}"#,
            r#"{"cameras": [{"name": "a", "ip": "1.2.3.4", "protocol": "ndi"}]}"#,
            r#"{"cameras": [{"name": "a", "ip": "1.2.3.4", "port": 70000}]}"#,
        ] {
            assert!(parse_config(bad).is_err(), "{bad}");
        }
    }
}
