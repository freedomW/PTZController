//! Game controller -> Sony BRC-X1000 (VISCA over IP) and Canon CR-N700 (XC protocol).
// no console window in release builds; messages appear in the app's log
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod calibrate;
mod config;
mod control;
mod ptz;

use std::path::PathBuf;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;
use sdl2::messagebox::{MessageBoxFlag, show_simple_message_box};
use serde_json::Value;

use calibrate::{AXES, DEADZONE_MAX, DEADZONE_MIN, Settings, Wizard};
use config::Form;
use control::{Message, Status};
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
        let _ = self.controller.send(Message::Calibrating(false));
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
            self.calibration_steps(ui);
            return;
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
            if ui.add_enabled(connected, egui::Button::new("Calibrate sticks")).clicked() {
                let name = status.controller.clone().unwrap_or_default();
                self.wizard = Some((name, Wizard::new()));
                self.last_reading = status.reading;
                self.sticks_notice.clear();
                let _ = self.controller.send(Message::Calibrating(true));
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
            let [pan, tilt, zoom] = status.axes.map(|axis| axis * 100.0);
            ui.monospace(format!("Pan {pan:+4.0} %   Tilt {tilt:+4.0} %   Zoom {zoom:+4.0} %"));
        }
        if status.waiting {
            ui.label("Release the sticks and buttons to resume control");
        }
    }

    fn calibration_steps(&mut self, ui: &mut egui::Ui) {
        let Some((name, wizard)) = &mut self.wizard else { return };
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
        egui::CentralPanel::default().show(ctx, |ui| {
            self.cameras(ui);
            ui.horizontal(|ui| {
                if ui.button("Add camera").clicked() {
                    self.forms.push(Form {
                        name: format!("Camera {}", self.forms.len() + 1),
                        ..Form::default()
                    });
                }
                if ui.button("Save and apply").clicked() {
                    self.save();
                }
                ui.label(&self.notice);
            });
            ui.small(format!("Settings file: {}", self.path.display()));
            ui.separator();
            self.stick_panel(ui, &status);
            ui.separator();
            egui::CollapsingHeader::new("Controller buttons").show(ui, |ui| {
                ui.label(
                    "Left stick: pan/tilt. Right stick: zoom. LT/RT: focus. Start: autofocus.\n\
                     LB/RB: previous/next camera. D-pad up/down: speed. Left stick click: home.\n\
                     A B X Y: recall preset 1-4. Hold Back with A B X Y: save preset.",
                );
            });
            ui.strong("Log");
            egui::ScrollArea::vertical().auto_shrink(false).stick_to_bottom(true).show(ui, |ui| {
                for line in LOG.lock().unwrap().iter() {
                    ui.monospace(line);
                }
            });
        });
    }
}

impl eframe::App for Window {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.draw(ctx);
        // live stick readings need quicker redraws than the log
        let milliseconds = if self.wizard.is_some() { 30 } else { 100 };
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
        viewport: egui::ViewportBuilder::default().with_inner_size([760.0, 560.0]),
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
