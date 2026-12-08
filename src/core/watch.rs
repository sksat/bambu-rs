//! Turning a stream of status snapshots into the events a watcher reports.
//!
//! A report says what the printer is doing now, not what just happened: a
//! pause that was resumed leaves nothing behind but a `RUNNING` state. The
//! [`Tracker`] remembers the previous snapshot so a watcher can say "paused"
//! and "resumed" as they happen.
//!
//! The report does not say who resumed a pause — the touchscreen, Bambu Studio
//! and the firmware's own retry all look the same — so [`Transition::Resumed`]
//! carries no initiator.

use serde::Serialize;

use super::status::{DeviceError, GcodeState, HmsAlert, PrinterStatus};

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "event", content = "detail", rename_all = "snake_case")]
pub enum Transition {
    /// Entered `PAUSE`, with whatever error and alerts were active then.
    Paused {
        error: Option<DeviceError>,
        hms: Vec<HmsAlert>,
    },
    /// Left `PAUSE` for `RUNNING`.
    Resumed,
    ErrorRaised(DeviceError),
    ErrorCleared(DeviceError),
    HmsRaised(HmsAlert),
    HmsCleared(HmsAlert),
}

#[derive(Debug, Clone, Default)]
pub struct Tracker {
    last: Option<Seen>,
}

#[derive(Debug, Clone)]
struct Seen {
    state: Option<GcodeState>,
    error: Option<DeviceError>,
    hms: Vec<HmsAlert>,
}

impl Tracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// The first snapshot only sets the baseline and yields nothing: what was
    /// already true when watching began did not happen during the watch.
    pub fn observe(&mut self, st: &PrinterStatus) -> Vec<Transition> {
        let now = Seen {
            state: st.state(),
            error: st.error.clone(),
            hms: st.hms.clone(),
        };
        let Some(prev) = self.last.replace(now.clone()) else {
            return Vec::new();
        };
        let mut out = Vec::new();

        let same_error = |a: &DeviceError, b: &DeviceError| a.code == b.code;
        match (&prev.error, &now.error) {
            (None, Some(e)) => out.push(Transition::ErrorRaised(e.clone())),
            (Some(e), None) => out.push(Transition::ErrorCleared(e.clone())),
            (Some(a), Some(b)) if !same_error(a, b) => {
                out.push(Transition::ErrorCleared(a.clone()));
                out.push(Transition::ErrorRaised(b.clone()));
            }
            _ => {}
        }

        let key = |a: &HmsAlert| (a.attr, a.raw_code);
        for a in &prev.hms {
            if !now.hms.iter().any(|b| key(a) == key(b)) {
                out.push(Transition::HmsCleared(a.clone()));
            }
        }
        for b in &now.hms {
            if !prev.hms.iter().any(|a| key(a) == key(b)) {
                out.push(Transition::HmsRaised(b.clone()));
            }
        }

        let paused = |s: Option<GcodeState>| s == Some(GcodeState::Pause);
        if !paused(prev.state) && paused(now.state) {
            out.push(Transition::Paused {
                error: now.error.clone(),
                hms: now.hms.clone(),
            });
        }
        if paused(prev.state) && now.state == Some(GcodeState::Running) {
            out.push(Transition::Resumed);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status(v: serde_json::Value) -> PrinterStatus {
        PrinterStatus::from_state(&json!({ "print": v }))
    }

    fn running() -> PrinterStatus {
        status(json!({ "gcode_state": "RUNNING", "print_error": 0, "hms": [] }))
    }

    /// The pause seen on the A1 mini: extrusion failed from AMS lite slot 1.
    fn paused_on_extrusion() -> PrinterStatus {
        status(json!({
            "gcode_state": "PAUSE",
            "print_error": 0x1200_8016u32,
            "hms": [ { "attr": 0x1200_2000u32, "code": 0x0002_0006u32 } ]
        }))
    }

    #[test]
    fn the_first_snapshot_is_only_a_baseline() {
        let mut t = Tracker::new();
        assert!(t.observe(&paused_on_extrusion()).is_empty());
    }

    #[test]
    fn a_pause_and_its_resume_are_reported_in_order() {
        let mut t = Tracker::new();
        assert!(t.observe(&running()).is_empty());

        let ev = t.observe(&paused_on_extrusion());
        assert_eq!(ev.len(), 3, "{ev:?}");
        assert!(matches!(&ev[0], Transition::ErrorRaised(e) if e.code == 0x1200_8016));
        assert!(
            matches!(&ev[1], Transition::HmsRaised(a) if a.code_hyphen == "1200-2000-0002-0006")
        );
        assert!(matches!(
            &ev[2],
            Transition::Paused { error: Some(e), hms } if e.code == 0x1200_8016 && hms.len() == 1
        ));

        let ev = t.observe(&running());
        assert!(matches!(&ev[0], Transition::ErrorCleared(e) if e.code == 0x1200_8016));
        assert!(matches!(&ev[1], Transition::HmsCleared(_)));
        assert_eq!(ev[2], Transition::Resumed);
    }

    #[test]
    fn an_unchanged_snapshot_yields_nothing() {
        let mut t = Tracker::new();
        t.observe(&paused_on_extrusion());
        assert!(t.observe(&paused_on_extrusion()).is_empty());
    }

    #[test]
    fn a_pause_without_an_error_is_still_a_pause() {
        let mut t = Tracker::new();
        t.observe(&running());
        let ev = t.observe(&status(json!({ "gcode_state": "PAUSE", "print_error": 0 })));
        assert_eq!(
            ev,
            vec![Transition::Paused {
                error: None,
                hms: vec![]
            }]
        );
    }

    #[test]
    fn leaving_a_pause_for_anything_but_running_is_not_a_resume() {
        let mut t = Tracker::new();
        t.observe(&status(json!({ "gcode_state": "PAUSE" })));
        assert!(
            t.observe(&status(json!({ "gcode_state": "FAILED" })))
                .is_empty()
        );
    }

    #[test]
    fn a_changed_error_code_is_a_clear_then_a_raise() {
        let mut t = Tracker::new();
        t.observe(&status(json!({ "print_error": 0x1200_8014u32 })));
        let ev = t.observe(&status(json!({ "print_error": 0x1200_8016u32 })));
        assert!(matches!(&ev[0], Transition::ErrorCleared(e) if e.code == 0x1200_8014));
        assert!(matches!(&ev[1], Transition::ErrorRaised(e) if e.code == 0x1200_8016));
    }
}
