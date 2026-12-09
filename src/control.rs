//! Reads the game controller and drives the cameras, on its own thread so the window can never
//! stall it.
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sdl2::controller::{Axis, Button, GameController};
use sdl2::event::Event;
use sdl2::joystick::{HatState, Joystick};
use serde_json::Value;

use crate::calibrate::{self, Settings};
use crate::config::CameraConfig;
use crate::find;
use crate::ptz::{App, Camera, Input, PORT, Visca, Xc, log};

pub enum Message {
    Apply(Vec<CameraConfig>),
    Sticks(Settings),
    /// While true (calibrating or testing buttons) the cameras are held still.
    Hold(bool),
    /// Ask these addresses whether they are VISCA cameras.
    Find(Vec<Ipv4Addr>),
    Quit,
}

#[derive(Default, Clone)]
pub struct Status {
    pub controller: Option<String>,
    pub camera: Option<String>,
    pub level: (usize, usize),
    /// Pan, tilt, zoom as the controller reports them, and after calibration.
    pub raw: [f32; 3],
    pub axes: [f32; 3],
    /// Counts readings, so the window can tell a new one from a repeat.
    pub reading: u64,
    /// Waiting for the sticks to be released after calibrating or testing.
    pub waiting: bool,
    pub monitor: Monitor,
}

// For controllers SDL does not recognise; override with "joystick" in config.json.
const RAW_AXES: [(&str, u32); 3] = [("pan", 0), ("tilt", 1), ("zoom", 3)];
const RAW_BUTTONS: [(&str, u32); 9] = [
    ("a", 0), ("b", 1), ("x", 2), ("y", 3), ("prev", 4),
    ("next", 5), ("save", 6), ("af", 7), ("home", 8),
];

/// Every button of the Xbox layout: name, SDL code, what it does here.
pub const BUTTONS: [(&str, Button, &str); 15] = [
    ("A", Button::A, "preset 1"),
    ("B", Button::B, "preset 2"),
    ("X", Button::X, "preset 3"),
    ("Y", Button::Y, "preset 4"),
    ("LB", Button::LeftShoulder, "previous camera"),
    ("RB", Button::RightShoulder, "next camera"),
    ("Back", Button::Back, "hold to save preset"),
    ("Start", Button::Start, "autofocus"),
    ("D-pad up", Button::DPadUp, "faster"),
    ("D-pad down", Button::DPadDown, "slower"),
    ("D-pad left", Button::DPadLeft, "not used"),
    ("D-pad right", Button::DPadRight, "not used"),
    ("Left stick click", Button::LeftStick, "home"),
    ("Right stick click", Button::RightStick, "not used"),
    ("Guide", Button::Guide, "not used"),
];

/// What the window shows beyond the values that drive the cameras.
#[derive(Default, Clone)]
pub struct Monitor {
    pub right_x: f32,
    /// Left and right trigger, 0..1.
    pub triggers: [f32; 2],
    /// Names of every button held, used or not.
    pub held: Vec<String>,
    /// A controller SDL does not recognise: buttons have numbers only.
    pub generic: bool,
}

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

    fn monitor(&self) -> Monitor {
        match self {
            Pad::Standard(pad) => {
                let axis = |code| pad.axis(code) as f32 / 32767.0;
                Monitor {
                    right_x: axis(Axis::RightX),
                    triggers: [axis(Axis::TriggerLeft), axis(Axis::TriggerRight)],
                    held: BUTTONS
                        .iter()
                        .filter(|(_, code, _)| pad.button(*code))
                        .map(|(name, _, _)| name.to_string())
                        .collect(),
                    generic: false,
                }
            }
            Pad::Raw(joystick) => {
                let mut held: Vec<String> = (0..joystick.num_buttons())
                    .filter(|&i| joystick.button(i).unwrap_or(false))
                    .map(|i| format!("Button {i}"))
                    .collect();
                if let Ok(hat) = joystick.hat(0)
                    && hat != HatState::Centered
                {
                    held.push(format!("Hat {hat:?}"));
                }
                Monitor { held, generic: true, ..Monitor::default() }
            }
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

pub fn drain_replies(socket: &UdpSocket, visca: &[(IpAddr, String)], seen: &mut HashSet<IpAddr>) {
    let mut data = [0u8; 64];
    // Windows reports each unreachable address as a receive error, with real replies queued
    // behind it, so only "nothing waiting" ends the drain. Capped so the sticks are never starved.
    for _ in 0..2000 {
        let (length, from) = match socket.recv_from(&mut data) {
            Ok(datagram) => datagram,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => continue,
        };
        if let IpAddr::V4(ip) = from.ip() {
            find::heard(ip, &data[..length]);
        }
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
    mut sticks: Settings,
) -> Result<(), String> {
    let socket = UdpSocket::bind(("0.0.0.0", PORT))
        .or_else(|_| {
            log(format!("Port {PORT} is busy (another PTZ program?); using a random port, so a search may miss Sony cameras"));
            UdpSocket::bind(("0.0.0.0", 0))
        })
        .map_err(|error| error.to_string())?;
    socket.set_nonblocking(true).map_err(|error| error.to_string())?;
    let socket = Arc::new(socket);

    sdl2::hint::set("SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS", "1"); // keep working unfocused
    // SDL has no window of its own here, so without its own thread nothing collects Windows'
    // controller messages: sticks, D-pad and most buttons read as untouched.
    sdl2::hint::set("SDL_JOYSTICK_THREAD", "1");
    let sdl = sdl2::init()?;
    let joysticks = sdl.joystick()?;
    let controllers = sdl.game_controller()?;
    let mut events = sdl.event_pump()?;

    let mut session: Option<Session> = None;
    let mut pad: Option<Pad> = None;
    let mut pad_name: Option<String> = None;
    let (mut hold, mut waiting) = (false, false);
    let mut reading = 0;
    'running: loop {
        // all of them: a dragged slider sends faster than this loop turns
        loop {
            match messages.try_recv() {
                Ok(Message::Apply(configs)) => {
                    if let Some(old) = session.take() {
                        old.end();
                    }
                    session = Some(Session::new(&socket, &configs));
                }
                Ok(Message::Sticks(new)) => sticks = new,
                Ok(Message::Hold(on)) => hold = on,
                Ok(Message::Find(hosts)) => find::ask(&socket, &hosts, PORT),
                Ok(Message::Quit) | Err(TryRecvError::Disconnected) => break 'running,
                Err(TryRecvError::Empty) => break,
            }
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
                    if !sticks.controllers.contains_key(&name) {
                        log("This controller is not calibrated yet");
                    }
                    pad_name = Some(name);
                    pad = Some(found);
                }
                Err(error) => log(format!("Cannot open controller: {error}")),
            }
        }
        let mut input = pad.as_ref().map_or_else(Input::default, |pad| pad.read(&mapping));
        let raw = [input.pan, input.tilt, input.zoom];
        if let Some(calibration) = pad_name.as_ref().and_then(|name| sticks.controllers.get(name)) {
            calibrate::apply(calibration, &mut input);
        }
        reading += 1;
        let mut now = Status {
            controller: pad_name.clone(),
            raw,
            axes: [input.pan, input.tilt, input.zoom],
            reading,
            monitor: pad.as_ref().map_or_else(Monitor::default, Pad::monitor),
            ..Status::default()
        };
        // Calibrating or testing must not move a camera or touch a preset, nor just after.
        let released = now.axes.iter().all(|axis| axis.abs() < sticks.deadzone)
            && input.focus.abs() <= 0.5
            && input.buttons.is_empty();
        waiting = hold || (waiting && !released);
        if waiting {
            input = Input::default();
        }
        now.waiting = waiting && !hold;
        if let Some(session) = &mut session {
            session.app.deadzone = sticks.deadzone;
            session.app.tick(&input);
            now.camera = Some(session.app.camera().name().to_string());
            now.level = session.app.level();
        }
        // also with no cameras saved yet: that is when a search is most useful
        match &mut session {
            Some(session) => drain_replies(&socket, &session.visca, &mut session.seen),
            None => drain_replies(&socket, &[], &mut HashSet::new()),
        }
        *status.lock().unwrap() = now;
        std::thread::sleep(Duration::from_millis(50)); // 20 Hz: faster floods the camera
    }
    if let Some(session) = session {
        session.end();
    }
    Ok(())
}
