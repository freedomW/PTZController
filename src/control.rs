//! Reads the game controller and drives the cameras, on its own thread so the window can never
//! stall it.
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sdl2::controller::{Axis, Button, GameController};
use sdl2::event::Event;
use sdl2::joystick::{HatState, Joystick};
use serde_json::Value;

use crate::config::CameraConfig;
use crate::ptz::{App, Camera, Input, PORT, Visca, Xc, log};

pub enum Message {
    Apply(Vec<CameraConfig>),
    Quit,
}

#[derive(Default, Clone)]
pub struct Status {
    pub controller: Option<String>,
    pub camera: Option<String>,
    pub level: (usize, usize),
}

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

fn drain_replies(socket: &UdpSocket, visca: &[(IpAddr, String)], seen: &mut HashSet<IpAddr>) {
    let mut data = [0u8; 64];
    // any error (nothing waiting, or Windows reporting an unreachable camera) ends the drain
    while let Ok((length, from)) = socket.recv_from(&mut data) {
        let Some((ip, name)) = visca.iter().find(|(ip, _)| *ip == from.ip()) else {
            continue;
        };
        if seen.insert(*ip) {
            log(format!("{name} is responding"));
        }
        if length > 10 && data[9] & 0xF0 == 0x60 {
            log(format!("{name} rejected a command: {:02x?}", &data[8..length]));
        }
    }
}

struct Session {
    app: App,
    visca: Vec<(IpAddr, String)>,
    seen: HashSet<IpAddr>,
}

impl Session {
    fn new(socket: &Arc<UdpSocket>, configs: &[CameraConfig]) -> Self {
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
        log(format!("Controlling {}", app.camera().name()));
        Session { app, visca, seen: HashSet::new() }
    }

    /// Stop the camera and make sure the stop has left before the cameras are dropped.
    fn end(mut self) {
        self.app.stop();
        for camera in &mut self.app.cameras {
            camera.close();
        }
    }
}

/// Runs until `Message::Quit`.
pub fn run(
    messages: Receiver<Message>,
    status: Arc<Mutex<Status>>,
    mapping: Value,
) -> Result<(), String> {
    let socket = UdpSocket::bind(("0.0.0.0", PORT))
        .or_else(|_| {
            log(format!("Port {PORT} is busy (another PTZ program?); using a random port"));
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

    let mut session: Option<Session> = None;
    let mut pad: Option<Pad> = None;
    let mut pad_name = None;
    loop {
        match messages.try_recv() {
            Ok(Message::Apply(configs)) => {
                if let Some(old) = session.take() {
                    old.end();
                }
                session = Some(Session::new(&socket, &configs));
            }
            Ok(Message::Quit) | Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => {}
        }
        for event in events.poll_iter() {
            if let Event::JoyButtonDown { button_idx, .. } = event
                && matches!(pad, Some(Pad::Raw(_)))
            {
                log(format!("joystick button {button_idx}"));
            }
        }
        if pad.as_ref().is_some_and(|pad| !pad.attached()) {
            if let Some(session) = &mut session {
                session.app.stop();
            }
            pad = None;
            pad_name = None;
            log("Controller unplugged");
        }
        if pad.is_none() && joysticks.num_joysticks().unwrap_or(0) > 0 {
            let opened = if controllers.is_game_controller(0) {
                controllers.open(0).map(Pad::Standard).map_err(|e| e.to_string())
            } else {
                joysticks.open(0).map(Pad::Raw).map_err(|e| e.to_string())
            };
            match opened {
                Ok(found) => {
                    let name = match &found {
                        Pad::Standard(pad) => pad.name(),
                        Pad::Raw(joystick) => format!("{} (generic mapping)", joystick.name()),
                    };
                    log(format!("Using {name}"));
                    pad_name = Some(name);
                    pad = Some(found);
                }
                Err(error) => log(format!("Cannot open controller: {error}")),
            }
        }
        let input = pad.as_ref().map_or_else(Input::default, |pad| pad.read(&mapping));
        let mut now = Status { controller: pad_name.clone(), ..Status::default() };
        if let Some(session) = &mut session {
            session.app.tick(&input);
            drain_replies(&socket, &session.visca, &mut session.seen);
            now.camera = Some(session.app.camera().name().to_string());
            now.level = session.app.level();
        }
        *status.lock().unwrap() = now;
        std::thread::sleep(Duration::from_millis(50)); // 20 Hz: faster floods the camera
    }
    if let Some(session) = session {
        session.end();
    }
    Ok(())
}
