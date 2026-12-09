//! Game controller -> Sony BRC-X1000 (VISCA over IP) and Canon CR-N700 (XC protocol).
// no console window in release builds; messages appear in the app's log
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod calibrate;
mod config;
mod control;
mod find;
mod ptz;

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;
use sdl2::messagebox::{MessageBoxFlag, show_simple_message_box};
use serde_json::Value;

use calibrate::{AXES, DEADZONE_MAX, DEADZONE_MIN, Settings, Wizard};
use config::Form;
use control::{BUTTONS, Message, Status};
use find::Found;
use ptz::{LOG, log};

struct Window {
    forms: Vec<Form>,
    joystick: Value,
    path: PathBuf,
    notice: String,
    controller: Sender<Message>,
    status: Arc<Mutex<Status>>,
    sticks: Settings,
    sticks_path: PathBuf,
    sticks_notice: String,
    /// The calibration in progress and the controller it is for.
    wizard: Option<(String, Wizard)>,
    last_reading: u64,
    testing: bool,
    /// Set while a camera search is running.
    search: Option<Receiver<Vec<Found>>>,
    found: Vec<Found>,
    search_notice: String,
}

impl Window {
    fn save(&mut self) {
        self.notice = match config::save(&self.path, &self.forms, &self.joystick) {
            Ok(cameras) => match self.controller.send(Message::Apply(cameras)) {
                Ok(()) => "Saved and applied".into(),
                Err(_) => "Saved, but camera control has stopped; restart the app".into(),
            },
            Err(error) => format!("Not saved. {error}"),
        };
    }

    fn cameras(&mut self, ui: &mut egui::Ui) {
        let field = |ui: &mut egui::Ui, text: &mut String, width: f32, hint: &str| {
            let size = [width, ui.spacing().interact_size.y];
            ui.add_sized(size, egui::TextEdit::singleline(text).hint_text(hint));
        };
        let mut remove = None;
        let only_one = self.forms.len() == 1;
        egui::Grid::new("cameras").striped(true).show(ui, |ui| {
            for heading in ["Name", "Protocol", "IP address", "Port", "User", "Password", ""] {
                ui.strong(heading);
            }
            ui.end_row();
            for (row, form) in self.forms.iter_mut().enumerate() {
                field(ui, &mut form.name, 130.0, "");
                egui::ComboBox::from_id_salt(row)
                    .selected_text(if form.xc { "XC (Canon)" } else { "VISCA (Sony)" })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut form.xc, false, "VISCA (Sony)");
                        ui.selectable_value(&mut form.xc, true, "XC (Canon)");
                    });
                field(ui, &mut form.ip, 110.0, "192.168.0.100");
                field(ui, &mut form.port, 55.0, &config::default_port(form.xc).to_string());
                ui.add_enabled_ui(form.xc, |ui| field(ui, &mut form.user, 70.0, ""));
                ui.add_enabled_ui(form.xc, |ui| {
                    let size = [80.0, ui.spacing().interact_size.y];
                    ui.add_sized(size, egui::TextEdit::singleline(&mut form.password).password(true));
                });
                if ui.add_enabled(!only_one, egui::Button::new("Remove")).clicked() {
                    remove = Some(row);
                }
                ui.end_row();
            }
        });
        if let Some(row) = remove {
            self.forms.remove(row);
        }
    }

    fn start_search(&mut self) {
        let hosts = find::local_hosts();
        self.found.clear();
        if hosts.is_empty() {
            self.search_notice = "No network connection to search".into();
            return;
        }
        let ranges: Vec<String> = hosts
            .iter()
            .map(|ip| {
                let [a, b, c, _] = ip.octets();
                format!("{a}.{b}.{c}.x")
            })
            .fold(Vec::new(), |mut ranges, range| {
                if ranges.last() != Some(&range) {
                    ranges.push(range);
                }
                ranges
            });
        self.search_notice = format!("Searching {} ...", ranges.join(", "));
        let (sender, receiver) = channel();
        let controller = self.controller.clone();
        let setup = find::setup_socket();
        if setup.is_none() {
            let port = find::SETUP_PORT;
            log(format!("Port {port} is busy (Sony setup tool open?): Sony names not read"));
        }
        let targets = find::broadcasts(&hosts);
        std::thread::spawn(move || {
            sender.send(find::search(&controller, hosts, 80, setup, &targets))
        });
        self.search = Some(receiver);
    }

    fn found_cameras(&mut self, ui: &mut egui::Ui) {
        if let Some(search) = &self.search {
            match search.try_recv() {
                Ok(found) => {
                    self.search_notice = match found.len() {
                        0 => "No cameras answered. Check they are on and on this network.".into(),
                        count => format!("{count} found"),
                    };
                    self.found = found;
                    self.search = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.search_notice = "The search failed".into();
                    self.search = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if !self.search_notice.is_empty() {
            ui.label(&self.search_notice);
        }
        let mut add = None;
        for camera in &self.found {
            let ip = camera.ip.to_string();
            let listed = self.forms.iter().any(|form| form.ip.trim() == ip);
            ui.horizontal(|ui| {
                let label = if listed { "In list" } else { "Add" };
                if ui.add_enabled(!listed, egui::Button::new(label)).clicked() {
                    add = Some((camera.name.clone(), camera.xc, ip.clone()));
                }
                ui.monospace(&ip);
                if !camera.name.is_empty() {
                    ui.strong(&camera.name);
                }
                ui.label(&camera.note);
            });
        }
        if let Some((mut name, xc, ip)) = add {
            if name.is_empty() {
                name = format!("Camera {}", self.forms.len() + 1);
            }
            self.forms.push(Form { name, xc, ip, ..Form::default() });
            self.notice = "Added. Enter any login, remove unused rows, then Save and apply".into();
        }
    }

    fn apply_sticks(&self) {
        let _ = self.controller.send(Message::Sticks(self.sticks.clone()));
    }

    fn save_sticks(&mut self) {
        if let Err(error) = calibrate::save(&self.sticks_path, &self.sticks) {
            self.sticks_notice = error;
        }
    }

    fn end_calibration(&mut self) {
        self.wizard = None;
        let _ = self.controller.send(Message::Hold(false));
    }

    fn set_testing(&mut self, on: bool) {
        self.testing = on;
        let _ = self.controller.send(Message::Hold(on));
    }

    fn stick_panel(&mut self, ui: &mut egui::Ui, status: &Status) {
        ui.strong("Sticks");
        if let Some((name, wizard)) = &mut self.wizard {
            if status.controller.as_ref() != Some(name) {
                self.sticks_notice = "Calibration cancelled: controller disconnected".into();
                self.end_calibration();
                return;
            }
            if status.reading != self.last_reading {
                self.last_reading = status.reading;
                wizard.sample(status.raw);
            }
            self.calibration_steps(ui, status);
            return;
        }
        if self.testing && status.controller.is_none() {
            self.set_testing(false);
        }

        let mut percent = self.sticks.deadzone * 100.0;
        let slider = ui.add(
            egui::Slider::new(&mut percent, DEADZONE_MIN * 100.0..=DEADZONE_MAX * 100.0)
                .step_by(0.5)
                .fixed_decimals(1)
                .suffix(" %")
                .text("Dead zone"),
        );
        if slider.changed() {
            self.sticks.deadzone = percent / 100.0;
            self.apply_sticks();
        }
        if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
            self.save_sticks();
        }
        ui.horizontal(|ui| {
            let connected = status.controller.is_some();
            let calibrate = egui::Button::new("Calibrate sticks");
            if ui.add_enabled(connected && !self.testing, calibrate).clicked() {
                let name = status.controller.clone().unwrap_or_default();
                self.wizard = Some((name, Wizard::new()));
                self.last_reading = status.reading;
                self.sticks_notice.clear();
                let _ = self.controller.send(Message::Hold(true));
            }
            if let Some(name) = &status.controller {
                if self.sticks.controllers.contains_key(name) {
                    ui.label("Calibrated");
                    if ui.button("Reset").clicked() {
                        self.sticks.controllers.remove(name);
                        self.sticks.deadzone = DEADZONE_MAX; // drift is no longer corrected
                        self.apply_sticks();
                        self.save_sticks();
                    }
                } else {
                    ui.label("Not calibrated");
                }
            }
            ui.label(&self.sticks_notice);
        });
        if status.controller.is_some() {
            let [pan, tilt, zoom] = status.axes;
            let monitor = &status.monitor;
            ui.horizontal(|ui| {
                let dead = self.sticks.deadzone;
                let left = egui::vec2(pan, tilt);
                stick(ui, "Left: pan / tilt", left, Some(dead), None);
                let right = egui::vec2(monitor.right_x, zoom);
                stick(ui, "Right: zoom (up / down)", right, Some(dead), None);
                triggers(ui, monitor.triggers);
            });
            ui.horizontal(|ui| {
                let label = if self.testing { "Stop testing" } else { "Test buttons" };
                if ui.button(label).clicked() {
                    self.set_testing(!self.testing);
                }
                if self.testing {
                    ui.label("Cameras are held: press anything, nothing is sent.");
                }
            });
            if self.testing {
                button_test(ui, &status.monitor);
            }
        }
        if status.waiting {
            ui.label("Release the sticks and buttons to resume control");
        }
    }

    fn calibration_steps(&mut self, ui: &mut egui::Ui, status: &Status) {
        let Some((name, wizard)) = &mut self.wizard else { return };
        // uncalibrated readings, with the area reached so far during step 2
        let [pan, tilt, zoom] = status.raw;
        let right_x = status.monitor.right_x;
        let reached = match wizard {
            Wizard::Range { low, high, .. } => Some((*low, *high)),
            Wizard::Rest { .. } => None,
        };
        ui.horizontal(|ui| {
            let area = |x: [f32; 2], y: [f32; 2]| {
                egui::Rect::from_x_y_ranges(x[0]..=x[1], y[0]..=y[1])
            };
            let left = reached.map(|(low, high)| area([low[0], high[0]], [low[1], high[1]]));
            stick(ui, "Left stick", egui::vec2(pan, tilt), None, left);
            // only up/down is measured: a narrow bar so it can be seen
            let right = reached.map(|(low, high)| area([-0.08, 0.08], [low[2], high[2]]));
            stick(ui, "Right stick", egui::vec2(right_x, zoom), None, right);
        });
        let outcome = wizard.result();
        let (mut cancel, mut finish) = (false, false);
        match wizard {
            Wizard::Rest { .. } => {
                ui.label("Step 1 of 2: let go of both sticks. Cameras are held still.");
                let ready = wizard.rest().is_some();
                ui.horizontal(|ui| {
                    if ui.add_enabled(ready, egui::Button::new("Next")).clicked() {
                        wizard.next();
                    }
                    cancel = ui.button("Cancel").clicked();
                    ui.label(if ready { "Ready" } else { "Measuring..." });
                });
            }
            Wizard::Range { center, low, high, .. } => {
                ui.label("Step 2 of 2: circle both sticks all the way to the edges.");
                for axis in 0..3 {
                    let below = (center[axis] - low[axis]) * 100.0;
                    let above = (high[axis] - center[axis]) * 100.0;
                    ui.monospace(format!("{:<5} -{below:3.0} %  +{above:3.0} %", AXES[axis]));
                }
                ui.horizontal(|ui| {
                    finish = ui.add_enabled(outcome.is_some(), egui::Button::new("Save")).clicked();
                    cancel = ui.button("Cancel").clicked();
                });
            }
        }
        if let Some(outcome) = outcome.filter(|_| finish) {
            let percent = outcome.deadzone * 100.0;
            self.sticks_notice = if outcome.creeps {
                format!("Saved, but this stick jitters past {percent:.0} % and may creep")
            } else {
                format!("Saved, dead zone {percent:.0} %")
            };
            self.sticks.controllers.insert(name.clone(), outcome.calibration);
            self.sticks.deadzone = outcome.deadzone;
            self.apply_sticks(); // before releasing the cameras
            self.save_sticks();
            self.end_calibration();
        } else if cancel {
            self.end_calibration();
        }
    }

    fn draw(&mut self, ctx: &egui::Context) {
        let status = self.status.lock().unwrap().clone();
        egui::TopBottomPanel::top("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let controller = status.controller.as_deref().unwrap_or("none, plug one in");
                ui.label(format!("Controller: {controller}"));
                if let Some(camera) = &status.camera {
                    ui.separator();
                    ui.label("Driving:");
                    ui.strong(camera);
                    ui.separator();
                    ui.label(format!("Speed {}/{}", status.level.0, status.level.1));
                }
            });
        });
        // before the central panel, which takes whatever is left
        egui::TopBottomPanel::bottom("log").resizable(true).default_height(110.0).show(ctx, |ui| {
            ui.strong("Log");
            egui::ScrollArea::vertical().auto_shrink(false).stick_to_bottom(true).show(ui, |ui| {
                for line in LOG.lock().unwrap().iter() {
                    ui.monospace(line);
                }
            });
        });
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                self.cameras(ui);
                ui.horizontal(|ui| {
                    if ui.button("Add camera").clicked() {
                        self.forms.push(Form {
                            name: format!("Camera {}", self.forms.len() + 1),
                            ..Form::default()
                        });
                    }
                    let idle = self.search.is_none();
                    if ui.add_enabled(idle, egui::Button::new("Find cameras")).clicked() {
                        self.start_search();
                    }
                    if ui.button("Save and apply").clicked() {
                        self.save();
                    }
                    ui.label(&self.notice);
                });
                self.found_cameras(ui);
                ui.small(format!("Settings file: {}", self.path.display()));
                ui.separator();
                self.stick_panel(ui, &status);
                ui.separator();
                egui::CollapsingHeader::new("Controller buttons").show(ui, |ui| {
                    ui.label(
                        "Left stick: pan/tilt. Right stick: zoom. LT/RT: focus. Start: autofocus.
                         LB/RB: previous/next camera. D-pad up/down: speed. Left stick click: home.
                         A B X Y: recall preset 1-4. Hold Back with A B X Y: save preset.",
                    );
                });
            });
        });
    }
}

/// A thumbstick: x to the right, y up, both -1..1. `reached` is in the same units.
fn stick(
    ui: &mut egui::Ui,
    label: &str,
    position: egui::Vec2,
    deadzone: Option<f32>,
    reached: Option<egui::Rect>,
) {
    const RADIUS: f32 = 45.0;
    ui.vertical(|ui| {
        // wide enough for the corners a square-gated stick can reach
        let (area, painter) = ui.allocate_painter(egui::vec2(170.0, 130.0), egui::Sense::hover());
        let center = area.rect.center();
        let at = |x: f32, y: f32| center + egui::vec2(x, -y) * RADIUS;
        let line = ui.visuals().widgets.noninteractive.fg_stroke;
        let accent = ui.visuals().selection.stroke.color;
        painter.circle_stroke(center, RADIUS, line);
        painter.line_segment([at(-1.0, 0.0), at(1.0, 0.0)], (0.5, line.color));
        painter.line_segment([at(0.0, -1.0), at(0.0, 1.0)], (0.5, line.color));
        if let Some(dead) = deadzone {
            let zone = egui::Rect::from_two_pos(at(-dead, -dead), at(dead, dead));
            painter.rect_stroke(zone, 0.0, line, egui::StrokeKind::Outside);
        }
        if let Some(area) = reached {
            let swept = egui::Rect::from_two_pos(
                at(area.min.x, area.min.y),
                at(area.max.x, area.max.y),
            );
            painter.rect_stroke(swept, 0.0, (2.0, accent), egui::StrokeKind::Inside);
        }
        painter.circle_filled(at(position.x, position.y), 5.0, accent);
        // + 0.0 turns -0 into 0
        let (x, y) = ((position.x * 100.0).round() + 0.0, (position.y * 100.0).round() + 0.0);
        ui.small(format!("{label}   {x:+.0} %, {y:+.0} %"));
    });
}

fn triggers(ui: &mut egui::Ui, [left, right]: [f32; 2]) {
    ui.vertical(|ui| {
        ui.add_space(40.0);
        for (value, label) in [(left, "LT: focus near"), (right, "RT: focus far")] {
            ui.add(egui::ProgressBar::new(value.clamp(0.0, 1.0)).desired_width(150.0).text(label));
        }
    });
}

/// Every button, lit while held.
fn button_test(ui: &mut egui::Ui, monitor: &control::Monitor) {
    if monitor.generic {
        let held = monitor.held.join(", ");
        ui.strong(if held.is_empty() { "Press a button".into() } else { held });
        return;
    }
    egui::Grid::new("buttons").show(ui, |ui| {
        for (index, (name, _, action)) in BUTTONS.iter().enumerate() {
            let held = monitor.held.iter().any(|held| held == name);
            let mut chip = egui::Frame::group(ui.style());
            let mut text = egui::RichText::new(format!("{name}: {action}"));
            if held {
                chip = chip.fill(ui.visuals().selection.bg_fill);
                text = text.strong().color(ui.visuals().strong_text_color());
            }
            chip.show(ui, |ui| ui.label(text));
            if index % 4 == 3 {
                ui.end_row();
            }
        }
    });
}

impl eframe::App for Window {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.draw(ctx);
        // live stick readings need quicker redraws than the log
        let milliseconds = if self.wizard.is_some() || self.testing { 30 } else { 100 };
        ctx.request_repaint_after(Duration::from_millis(milliseconds));
    }
}

fn main() {
    let path = config::path();
    let example = || config::parse(config::EXAMPLE).expect("built-in example is tested");
    // A missing or broken file never stops the app; the window is where it gets fixed.
    let (cameras, joystick, usable, notice) = match std::fs::read_to_string(&path) {
        Ok(text) => match config::parse(&text) {
            Ok((cameras, joystick)) => (cameras, joystick, true, String::new()),
            Err(error) => {
                let (cameras, joystick) = example();
                (cameras, joystick, false, format!("Settings file is broken: {error}"))
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let (cameras, joystick) = example();
            let notice = "Enter your camera IP addresses, then Save and apply".into();
            (cameras, joystick, false, notice)
        }
        Err(error) => {
            let (cameras, joystick) = example();
            (cameras, joystick, false, format!("Cannot read settings: {error}"))
        }
    };

    let sticks_path = path.with_file_name("controller.json");
    let (sticks, warning) = calibrate::load(&sticks_path);
    if let Some(warning) = warning {
        log(warning);
    }

    let (sender, receiver) = channel();
    let status = Arc::new(Mutex::new(Status::default()));
    let window = Window {
        forms: cameras.iter().map(Form::from).collect(),
        joystick: joystick.clone(),
        path: path.clone(),
        notice,
        controller: sender.clone(),
        status: status.clone(),
        sticks: sticks.clone(),
        sticks_path,
        sticks_notice: String::new(),
        wizard: None,
        last_reading: 0,
        testing: false,
        search: None,
        found: Vec::new(),
        search_notice: String::new(),
    };
    if usable {
        let _ = sender.send(Message::Apply(cameras)); // never drive the example addresses
    }
    let worker = std::thread::spawn(move || {
        if let Err(error) = control::run(receiver, status, joystick, sticks) {
            log(format!("Camera control stopped: {error}"));
        }
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([760.0, 640.0]),
        ..Default::default()
    };
    let shown = eframe::run_native("PTZ Controller", options, Box::new(|_| Ok(Box::new(window))));

    // window closed: stop the cameras before the process ends
    let _ = sender.send(Message::Quit);
    let _ = worker.join();
    if let Err(error) = shown {
        // never vanish silently: there is no console to read
        let _ = show_simple_message_box(
            MessageBoxFlag::ERROR,
            "PTZ Controller",
            &format!("The window could not open: {error}"),
            None,
        );
    }
}
