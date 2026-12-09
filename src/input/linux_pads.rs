//! Whether a game controller is plugged in on Linux, found without starting gilrs.
//!
//! gilrs's controller reading is cheap on Linux, as the kernel sends events, but
//! it starts a thread for rumble that wakes up 20 times a second for as long as
//! the game runs, plus one more that waits for hotplug. A game nobody holds a
//! controller for shouldn't pay for that, so love2drs only starts gilrs once a
//! controller is plugged in. From then on gilrs follows them itself.
//!
//! gilrs takes any input device that udev marks with `ID_INPUT_JOYSTICK=1` for a
//! controller, and udev marks some that aren't: a keyboard running QMK firmware
//! has a "System Control" device with hat axes, which is enough for udev. Games
//! then saw a controller that never sends a thing, and a frame cap kept waking
//! up to read it. So a controller here also has to have a button that only
//! controllers have, which [`looks_like_a_controller`] checks for each one
//! gilrs reports, too.
//!
//! udev keeps what it knows about each device in `/run/udev/data`, and the
//! kernel lists each device's buttons in `/sys/class/input`, so looking is a
//! listing of `/dev/input` and, for devices not seen before, two small files each.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};

/// How often to look.
const CENSUS_TIME: Duration = Duration::from_millis(500);
const INPUT_DIR: &str = "/dev/input";
const UDEV_DATA: &str = "/run/udev/data";
const SYS_INPUT: &str = "/sys/class/input";

/// Buttons that only controllers have: `BTN_JOYSTICK` (`BTN_TRIGGER`) up to
/// `BTN_THUMBR`, which covers the stick buttons of joysticks and wheels and every
/// gamepad's face, shoulder and stick buttons, and `BTN_TRIGGER_HAPPY`, which
/// some pads use for the rest.
const CONTROLLER_BUTTONS: [std::ops::RangeInclusive<usize>; 2] = [0x120..=0x13e, 0x2c0..=0x2e7];

/// Looks for controllers until there is one.
pub(crate) struct Watch {
    next_look: Option<Instant>,
    /// Each event device by name, and whether udev calls it a controller.
    known: HashMap<OsString, bool>,
}

impl Watch {
    pub(crate) fn new() -> Self {
        Watch {
            next_look: None,
            known: HashMap::new(),
        }
    }

    /// Whether gilrs is needed: a controller is plugged in, or there's no telling.
    /// Only looks every [`CENSUS_TIME`], and says no in between.
    pub(crate) fn wants_gilrs(&mut self, now: Instant) -> bool {
        if self.next_look.is_some_and(|at| now < at) {
            return false;
        }
        self.next_look = Some(now + CENSUS_TIME);
        // Without udev's records (some containers), gilrs finds controllers its
        // own way, so it has to run.
        if !Path::new(UDEV_DATA).is_dir() {
            return true;
        }
        let Ok(entries) = std::fs::read_dir(INPUT_DIR) else {
            return true;
        };
        let mut seen = HashMap::with_capacity(self.known.len());
        let mut found = false;
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.as_encoded_bytes().starts_with(b"event") {
                continue;
            }
            let is_pad = match self.known.get(&name) {
                Some(&is_pad) => Some(is_pad),
                None => is_controller(&entry.path(), &name),
            };
            // With no answer, udev hasn't got to it yet. It isn't remembered,
            // so it's read again next time.
            if let Some(is_pad) = is_pad {
                found |= is_pad;
                seen.insert(name, is_pad);
            }
        }
        self.known = seen;
        found
    }
}

/// Whether the device node `path`, named `name` in `/dev/input`, is a controller
/// to udev and has a controller's buttons, or `None` if udev has no record of it
/// yet.
fn is_controller(path: &Path, name: &OsString) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;

    let rdev = std::fs::metadata(path).ok()?.rdev();
    let record = std::fs::read(udev_record(rdev)).ok()?;
    if !says_controller(&record) {
        return Some(false);
    }
    // Without the list of buttons, trust udev.
    let buttons = Path::new(SYS_INPUT)
        .join(name)
        .join("device/capabilities/key");
    Some(std::fs::read_to_string(buttons).map_or(true, |keys| has_controller_buttons(&keys)))
}

/// Whether a device that gilrs reports is a controller: one of the input devices
/// with its name and ids has a controller's buttons. When none of them can be
/// found, there's no telling, so it counts as one.
pub(crate) fn looks_like_a_controller(
    name: &str,
    vendor: Option<u16>,
    product: Option<u16>,
) -> bool {
    let Ok(entries) = std::fs::read_dir(SYS_INPUT) else {
        return true;
    };
    let mut found = false;
    for entry in entries.flatten() {
        if !entry.file_name().as_encoded_bytes().starts_with(b"event") {
            continue;
        }
        let device = entry.path().join("device");
        let read = |file: &str| std::fs::read_to_string(device.join(file)).ok();
        let id = |file: &str| read(file).and_then(|s| u16::from_str_radix(s.trim(), 16).ok());
        let same = read("name").is_some_and(|n| n.trim_end_matches('\n') == name)
            && vendor.is_none_or(|v| id("id/vendor") == Some(v))
            && product.is_none_or(|p| id("id/product") == Some(p));
        if !same {
            continue;
        }
        match read("capabilities/key") {
            Some(keys) if has_controller_buttons(&keys) => return true,
            Some(_) => found = true,
            None => return true,
        }
    }
    !found
}

/// Whether a device's buttons, as the kernel lists them in `capabilities/key`
/// (a bitmap in hex words, the highest first), include a controller's.
fn has_controller_buttons(keys: &str) -> bool {
    let word_bits = usize::BITS as usize;
    keys.split_whitespace().rev().enumerate().any(|(i, word)| {
        let Ok(word) = usize::from_str_radix(word, 16) else {
            return false;
        };
        (0..word_bits)
            .filter(|bit| word >> bit & 1 == 1)
            .map(|bit| i * word_bits + bit)
            .any(|code| CONTROLLER_BUTTONS.iter().any(|r| r.contains(&code)))
    })
}

/// Where udev keeps what it knows about the character device `rdev`.
fn udev_record(rdev: u64) -> String {
    // glibc's `major` and `minor`.
    let major = ((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff);
    let minor = (rdev & 0xff) | ((rdev >> 12) & !0xff);
    format!("{UDEV_DATA}/c{major}:{minor}")
}

/// Whether a udev record has the property gilrs looks for.
fn says_controller(record: &[u8]) -> bool {
    record
        .split(|&b| b == b'\n')
        .any(|line| line == b"E:ID_INPUT_JOYSTICK=1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_udevs_record_of_a_device() {
        // /dev/input/event5 is 13:69; makedev(13, 69) in glibc's encoding.
        assert_eq!(udev_record((13 << 8) | 69), "/run/udev/data/c13:69");
        // Minors past 255 spill into the high bits.
        let rdev = (13u64 << 8) | (0x1234u64 & 0xff) | ((0x1234u64 & !0xff) << 12);
        assert_eq!(udev_record(rdev), "/run/udev/data/c13:4660");
    }

    #[test]
    fn reads_the_controller_property() {
        let pad = b"I:123\nE:ID_INPUT=1\nE:ID_INPUT_JOYSTICK=1\nG:seat\n";
        let mouse = b"I:123\nE:ID_INPUT=1\nE:ID_INPUT_MOUSE=1\n";
        assert!(says_controller(pad));
        assert!(!says_controller(mouse));
        assert!(!says_controller(b"E:ID_INPUT_JOYSTICK=10\n"));
    }

    #[test]
    fn tells_a_controller_from_a_keyboard() {
        // A QMK keyboard's "System Control" device, which udev calls a joystick:
        // consumer keys and hat axes, but no controller buttons.
        let keyboard =
            "c000 0 0 40000001000000 1200000000 0 100000800000000 40000010cc00 10168000000000 0";
        assert!(!has_controller_buttons(keyboard));
        // An Xbox pad through xpad: BTN_SOUTH (0x130) and friends, in the fifth word.
        let xbox = "7cdb000000000000 0 0 0 0";
        assert!(has_controller_buttons(xbox));
        // A generic USB pad: BTN_TRIGGER (0x120) up to BTN_BASE6 (0x12b).
        assert!(has_controller_buttons("fff00000000 0 0 0 0"));
        // A pad with only BTN_TRIGGER_HAPPY1 (0x2c0), in the twelfth word.
        assert!(has_controller_buttons("1 0 0 0 0 0 0 0 0 0 0 0"));
        assert!(
            !has_controller_buttons("1 0 0 0 0 0 0 0 0 0 0"),
            "0x280 is not one"
        );
        assert!(!has_controller_buttons(""));
    }

    #[test]
    fn looks_no_more_often_than_it_should() {
        let mut watch = Watch::new();
        let now = Instant::now();
        // On this machine there may or may not be a controller; either way the
        // next look is a census apart.
        watch.wants_gilrs(now);
        assert!(!watch.wants_gilrs(now + CENSUS_TIME / 2));
    }
}
