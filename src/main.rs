//! Game controller -> Sony BRC-X1000 (VISCA over IP) and Canon CR-N700 (XC protocol).
// no console window in release builds; messages appear in the app's log
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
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
        ctx.request_repaint_after(Duration::from_millis(250)); // keep status and log current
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

    let (sender, receiver) = channel();
    let status = Arc::new(Mutex::new(Status::default()));
    let window = Window {
        forms: cameras.iter().map(Form::from).collect(),
        joystick: joystick.clone(),
        path: path.clone(),
        notice,
        controller: sender.clone(),
        status: status.clone(),
    };
    if usable {
        let _ = sender.send(Message::Apply(cameras)); // never drive the example addresses
    }
    let worker = std::thread::spawn(move || {
        if let Err(error) = control::run(receiver, status, joystick) {
            log(format!("Camera control stopped: {error}"));
        }
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([760.0, 480.0]),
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
