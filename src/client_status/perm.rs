//! What the controlled side may do on this machine, for the snapshot's `perm`. Read with `sys`,
//! on the reporter's own thread, and only by a process that serves connections. What a platform
//! does not tell, or tells only by trying, is `None` (null).

use serde_json::{json, Value};

#[derive(Debug, Default, PartialEq, Eq)]
struct Perm {
    /// The screen can be captured.
    screen: Option<bool>,
    /// Keyboard and mouse can be driven.
    input: Option<bool>,
    /// `x11` or `wayland` (Linux).
    display: Option<&'static str>,
    /// The machine sits at the login screen or is locked (Windows).
    locked: Option<bool>,
    /// Installed, not run as a portable copy (Windows).
    installed: Option<bool>,
    /// Battery optimization may stop the app in the background (Android).
    battery_opt: Option<bool>,
}

impl Perm {
    fn value(&self) -> Value {
        json!({
            "screen": self.screen, "input": self.input, "display": self.display,
            "locked": self.locked, "installed": self.installed, "battery_opt": self.battery_opt
        })
    }
}

pub(super) fn sample() -> Value {
    read().value()
}

/// Without prompting: a prompt is the app's to show, never the report's.
#[cfg(target_os = "macos")]
fn read() -> Perm {
    Perm {
        screen: Some(crate::platform::macos::is_can_screen_recording(false)),
        input: Some(crate::platform::macos::is_process_trusted(false)),
        ..Default::default()
    }
}

/// Capture and input are known only by trying them.
#[cfg(target_os = "windows")]
fn read() -> Perm {
    Perm {
        locked: Some(crate::platform::is_prelogin() || crate::platform::is_locked()),
        installed: Some(crate::platform::is_installed()),
        ..Default::default()
    }
}

/// On Wayland capture and input wait for the portal's consent, which no one can see ahead.
#[cfg(target_os = "linux")]
fn read() -> Perm {
    Perm {
        display: Some(if crate::platform::is_x11() {
            "x11"
        } else {
            "wayland"
        }),
        ..Default::default()
    }
}

#[cfg(target_os = "android")]
fn read() -> Perm {
    android(&scrap::android::ffi::call_application_host_perms().unwrap_or_default())
}

#[cfg(target_os = "ios")]
fn read() -> Perm {
    Perm::default()
}

/// `MainApplication.rustHostPerms`' answer: a JSON object of `screen`, `input` and
/// `battery_opt`, each a boolean or null. Anything else is no answer.
#[cfg(any(target_os = "android", test))]
fn android(answer: &str) -> Perm {
    let answer: Value = serde_json::from_str(answer).unwrap_or_default();
    let flag = |key: &str| answer.get(key).and_then(Value::as_bool);
    Perm {
        screen: flag("screen"),
        input: flag("input"),
        battery_opt: flag("battery_opt"),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_field_is_there_and_unknown_is_null() {
        let value = Perm::default().value();
        let fields = value.as_object().unwrap();
        assert_eq!(fields.len(), 6);
        assert!(fields.values().all(Value::is_null));
        // Whatever this platform reads, it has the same six fields.
        assert_eq!(sample().as_object().unwrap().len(), 6);
    }

    #[test]
    fn android_answers_are_read_strictly() {
        assert_eq!(
            android(r#"{"screen":true,"input":false,"battery_opt":null}"#),
            Perm {
                screen: Some(true),
                input: Some(false),
                ..Default::default()
            }
        );
        assert_eq!(
            android(r#"{"screen":"true","input":1,"battery_opt":true,"display":"x11"}"#),
            Perm {
                battery_opt: Some(true),
                ..Default::default()
            }
        );
        for answer in ["", "null", "[]", "not json"] {
            assert_eq!(android(answer), Perm::default(), "{answer}");
        }
    }
}
