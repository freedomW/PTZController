//! Stick calibration and dead zone, saved in controller.json beside config.json.
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;

use serde_json::{Value, json};

use crate::config;
use crate::ptz::Input;

pub const DEADZONE_MIN: f32 = 0.05;
pub const DEADZONE_MAX: f32 = 0.08;
pub const AXES: [&str; 3] = ["Pan", "Tilt", "Zoom"];
const REST_SAMPLES: usize = 30; // 1.5 s at 20 Hz
const STILL: f32 = 0.1;

/// What one stick axis reads when released and at its two ends.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Axis {
    pub center: f32,
    pub min: f32,
    pub max: f32,
}

impl Axis {
    /// A narrow side would turn a tiny movement into full camera speed, so refuse it.
    pub fn usable(&self) -> bool {
        self.center.abs() <= 0.3 && self.max - self.center >= 0.5 && self.center - self.min >= 0.5
    }

    /// Raw reading to -1..1 with the resting point at 0.
    pub fn apply(&self, raw: f32) -> f32 {
        let offset = raw - self.center;
        let span = if offset >= 0.0 { self.max - self.center } else { self.center - self.min };
        (offset / span).clamp(-1.0, 1.0)
    }
}

/// Pan, tilt, zoom.
pub type Calibration = [Axis; 3];

pub fn apply(calibration: &Calibration, input: &mut Input) {
    let [pan, tilt, zoom] = calibration;
    input.pan = pan.apply(input.pan);
    input.tilt = tilt.apply(input.tilt);
    input.zoom = zoom.apply(input.zoom);
}

#[derive(Clone, PartialEq, Debug)]
pub struct Settings {
    pub deadzone: f32,
    /// By controller name: one pad's offsets would make another drift.
    pub controllers: BTreeMap<String, Calibration>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { deadzone: DEADZONE_MAX, controllers: BTreeMap::new() }
    }
}

fn parse(text: &str) -> Result<Settings, String> {
    let file: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let deadzone = file["deadzone"].as_f64().ok_or("no dead zone")? as f32;
    let mut settings = Settings {
        deadzone: deadzone.clamp(DEADZONE_MIN, DEADZONE_MAX),
        ..Settings::default()
    };
    for (name, axes) in file["controllers"].as_object().into_iter().flatten() {
        let mut calibration = [Axis { center: 0.0, min: 0.0, max: 0.0 }; 3];
        for (index, axis) in calibration.iter_mut().enumerate() {
            let number = |part: usize| {
                axes[index][part].as_f64().map(|n| n as f32).ok_or(format!("{name}: bad number"))
            };
            *axis = Axis { center: number(0)?, min: number(1)?, max: number(2)? };
            if !axis.usable() {
                return Err(format!("{name}: {} range is unusable", AXES[index]));
            }
        }
        settings.controllers.insert(name.clone(), calibration);
    }
    Ok(settings)
}

/// A missing file is normal; a bad one is reported and ignored.
pub fn load(path: &Path) -> (Settings, Option<String>) {
    let result = match std::fs::read_to_string(path) {
        Ok(text) => parse(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(error) => Err(error.to_string()),
    };
    match result {
        Ok(settings) => (settings, None),
        Err(error) => (Settings::default(), Some(format!("Calibration ignored: {error}"))),
    }
}

pub fn save(path: &Path, settings: &Settings) -> Result<(), String> {
    let controllers: serde_json::Map<String, Value> = settings
        .controllers
        .iter()
        .map(|(name, axes)| (name.clone(), json!(axes.map(|a| [a.center, a.min, a.max]))))
        .collect();
    let file = json!({ "deadzone": settings.deadzone, "controllers": controllers });
    config::write(path, &format!("{file:#}"))
}

/// The two calibration steps: sticks released, then sticks moved to their edges.
pub enum Wizard {
    Rest { recent: VecDeque<[f32; 3]> },
    Range { center: [f32; 3], noise: [f32; 3], low: [f32; 3], high: [f32; 3] },
}

pub struct Outcome {
    pub calibration: Calibration,
    pub deadzone: f32,
    /// The stick jitters more than the largest dead zone covers.
    pub creeps: bool,
}

impl Wizard {
    pub fn new() -> Self {
        Wizard::Rest { recent: VecDeque::new() }
    }

    pub fn sample(&mut self, raw: [f32; 3]) {
        match self {
            Wizard::Rest { recent } => {
                recent.push_back(raw);
                if recent.len() > REST_SAMPLES {
                    recent.pop_front();
                }
            }
            Wizard::Range { low, high, .. } => {
                for axis in 0..3 {
                    low[axis] = low[axis].min(raw[axis]);
                    high[axis] = high[axis].max(raw[axis]);
                }
            }
        }
    }

    /// Resting point and jitter, once the sticks have been still long enough.
    pub fn rest(&self) -> Option<([f32; 3], [f32; 3])> {
        let Wizard::Rest { recent } = self else { return None };
        if recent.len() < REST_SAMPLES {
            return None;
        }
        let (mut center, mut noise) = ([0.0; 3], [0.0; 3]);
        for axis in 0..3 {
            let values = || recent.iter().map(|sample| sample[axis]);
            center[axis] = values().sum::<f32>() / recent.len() as f32;
            noise[axis] = values().map(|v| (v - center[axis]).abs()).fold(0.0, f32::max);
            if noise[axis] > STILL || center[axis].abs() > 0.3 {
                return None;
            }
        }
        Some((center, noise))
    }

    pub fn next(&mut self) {
        if let Some((center, noise)) = self.rest() {
            *self = Wizard::Range { center, noise, low: center, high: center };
        }
    }

    /// Ready once every axis has been moved far enough both ways.
    pub fn result(&self) -> Option<Outcome> {
        let Wizard::Range { center, noise, low, high } = self else { return None };
        let calibration: Calibration =
            std::array::from_fn(|i| Axis { center: center[i], min: low[i], max: high[i] });
        if !calibration.iter().all(Axis::usable) {
            return None;
        }
        let jitter = (0..3)
            .map(|i| noise[i] / (high[i] - center[i]).min(center[i] - low[i]))
            .fold(0.0, f32::max);
        // the smallest whole percent above the jitter, kept within 5-8
        let percent = (jitter * 100.0).floor() + 1.0;
        Some(Outcome {
            calibration,
            deadzone: (percent / 100.0).clamp(DEADZONE_MIN, DEADZONE_MAX),
            creeps: jitter >= DEADZONE_MAX,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled(sample: [f32; 3]) -> Wizard {
        let mut wizard = Wizard::new();
        for _ in 0..REST_SAMPLES {
            wizard.sample(sample);
        }
        wizard
    }

    #[test]
    fn off_centre_stick_rests_at_zero_and_reaches_both_ends() {
        let axis = Axis { center: 0.1, min: -0.9, max: 0.9 };
        assert!(axis.usable());
        assert_eq!(axis.apply(0.1), 0.0);
        assert_eq!((axis.apply(0.9), axis.apply(-0.9), axis.apply(1.0)), (1.0, -1.0, 1.0));
        assert!((axis.apply(0.5) - 0.5).abs() < 1e-6 && (axis.apply(-0.4) + 0.5).abs() < 1e-6);
        assert!(!Axis { center: 0.0, min: -1.0, max: 0.0 }.usable());
        assert!(!Axis { center: 0.6, min: -1.0, max: 1.0 }.usable());
    }

    #[test]
    fn wizard_measures_and_picks_a_dead_zone() {
        let mut wizard = filled([0.02, -0.03, 0.0]);
        assert!(wizard.result().is_none());
        wizard.next();
        wizard.sample([1.0, 1.0, 1.0]);
        assert!(wizard.result().is_none(), "one side only is not enough");
        wizard.sample([-1.0, -1.0, -1.0]);
        let outcome = wizard.result().unwrap();
        let tilt = outcome.calibration[1];
        assert!((tilt.center + 0.03).abs() < 1e-6);
        assert_eq!((tilt.min, tilt.max), (-1.0, 1.0));
        assert_eq!((outcome.deadzone, outcome.creeps), (DEADZONE_MIN, false));

        let mut noisy = filled([0.0; 3]);
        noisy.sample([0.09, 0.0, 0.0]); // jitter above 8 %
        noisy.next();
        noisy.sample([1.0; 3]);
        noisy.sample([-1.0; 3]);
        let outcome = noisy.result().unwrap();
        assert_eq!((outcome.deadzone, outcome.creeps), (DEADZONE_MAX, true));

        assert!(filled([0.5, 0.0, 0.0]).rest().is_none(), "stick held over");
    }

    #[test]
    fn saved_calibration_loads_back_and_bad_files_are_ignored() {
        let folder = std::env::temp_dir().join(format!("ptz-cal-{}", std::process::id()));
        let path = folder.join("controller.json");
        assert_eq!(load(&path), (Settings::default(), None));
        let mut settings = Settings { deadzone: 0.06, ..Settings::default() };
        settings.controllers.insert("Pad".into(), [Axis { center: 0.1, min: -1.0, max: 1.0 }; 3]);
        save(&path, &settings).unwrap();
        assert_eq!(load(&path), (settings, None));

        std::fs::write(&path, r#"{"deadzone": 0.05, "controllers": {"Pad": [[0,0,0]]}}"#).unwrap();
        let (loaded, warning) = load(&path);
        assert_eq!(loaded, Settings::default());
        assert!(warning.is_some());
        std::fs::remove_dir_all(folder).unwrap();
    }
}
