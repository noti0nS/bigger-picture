//! The PlayStation 5 controller. XInput does not know it, so its own reports are read here and turned
//! into the same `Pad` as an Xbox controller's: Cross is A, Circle is B, Square is X, Triangle is Y,
//! Options is Menu, Create is View and PS is the Xbox button.
use crate::battery::Charge;
use crate::keyboard::{Pad, XBOX};
use std::sync::{Mutex, Once};
use std::time::Duration;
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE};
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::UI::Input::XboxController::*;
use windows::core::{GUID, HSTRING, PCWSTR};

/// Every HID device that can be opened.
const HID: GUID = GUID::from_u128(0x4d1e55b2_f16f_11cf_88cb_001111000030);
/// How often to look for one that was just turned on.
const LOOK: Duration = Duration::from_secs(2);

struct Found {
    path: String,
    /// None until its first report.
    pad: Option<Pad>,
    charge: Option<Charge>,
}

/// The ones being read now.
static ALL: Mutex<Vec<Found>> = Mutex::new(Vec::new());

fn all() -> std::sync::MutexGuard<'static, Vec<Found>> {
    ALL.lock().unwrap_or_else(|e| e.into_inner())
}

/// What each connected one is doing.
pub fn pads() -> Vec<Pad> {
    start();
    all().iter().filter_map(|f| f.pad).collect()
}

pub fn charges() -> Vec<Charge> {
    all().iter().filter_map(|f| f.charge).collect()
}

pub fn connected() -> bool {
    !all().is_empty()
}

/// Looks for controllers from now on. Each one is read in a thread of its own.
pub fn start() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::thread::spawn(|| {
            loop {
                for path in paths() {
                    if !all().iter().any(|f| f.path == path)
                        && let Some(device) = open(&path)
                    {
                        all().push(Found { path: path.clone(), pad: None, charge: None });
                        // A handle is only a number, but it does not say it can go to another thread.
                        let device = device.0 as usize;
                        std::thread::spawn(move || follow(HANDLE(device as *mut _), &path));
                    }
                }
                std::thread::sleep(LOOK);
            }
        });
    });
}

fn paths() -> Vec<String> {
    let mut len = 0;
    let how = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
    unsafe {
        if CM_Get_Device_Interface_List_SizeW(&mut len, &HID, PCWSTR::null(), how) != CR_SUCCESS || len == 0 {
            return Vec::new();
        }
        let mut list = vec![0u16; len as usize];
        if CM_Get_Device_Interface_ListW(&HID, PCWSTR::null(), &mut list, how) != CR_SUCCESS {
            return Vec::new();
        }
        list.split(|c| *c == 0).filter(|p| !p.is_empty()).map(String::from_utf16_lossy).filter(|p| is_dualsense(p)).collect()
    }
}

/// By cable the path has `vid_054c&pid_0ce6`, and on Bluetooth `_vid&0002054c_pid&0ce6`.
fn is_dualsense(path: &str) -> bool {
    let path = path.to_lowercase();
    path.contains("vid_054c&pid_0ce6") || path.contains("054c_pid&0ce6")
}

fn is_bluetooth(path: &str) -> bool {
    path.to_lowercase().contains("_pid&")
}

/// Shared, so Steam and games go on using it.
fn open(path: &str) -> Option<HANDLE> {
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
    unsafe { CreateFileW(&HSTRING::from(path), GENERIC_READ.0, share, None, OPEN_EXISTING, FILE_FLAGS_AND_ATTRIBUTES(0), None) }.ok()
}

/// Reads it until it is turned off or unplugged.
fn follow(device: HANDLE, path: &str) {
    let bluetooth = is_bluetooth(path);
    // Longer than any of its reports: 64 bytes by cable, 78 on Bluetooth.
    let mut report = [0u8; 256];
    let mut len = 0;
    while unsafe { ReadFile(device, Some(&mut report), Some(&mut len), None) }.is_ok() {
        let Some((pad, charge)) = parse(&report[..len as usize], bluetooth) else { continue };
        if let Some(f) = all().iter_mut().find(|f| f.path == path) {
            f.pad = Some(pad);
            f.charge = charge.or(f.charge);
        }
    }
    all().retain(|f| f.path != path);
    let _ = unsafe { CloseHandle(device) };
}

/// One report. On Bluetooth it sends a short one, without the battery, until a program such as Steam
/// asks for the full one, which is the one of the cable a byte later.
fn parse(report: &[u8], bluetooth: bool) -> Option<(Pad, Option<Charge>)> {
    let (id, body) = report.split_first()?;
    match (id, bluetooth) {
        (0x01, false) => full(body),
        (0x31, true) => full(body.get(1..)?),
        (0x01, true) => {
            let b = body.get(..9)?;
            Some((pad([b[0], b[1], b[2], b[3]], [b[7], b[8]], [b[4], b[5], b[6]]), None))
        }
        _ => None,
    }
}

fn full(b: &[u8]) -> Option<(Pad, Option<Charge>)> {
    let status = *b.get(52)?;
    Some((pad([b[0], b[1], b[2], b[3]], [b[4], b[5]], [b[7], b[8], b[9]]), charge(status)))
}

/// Tens of percent in the low half, and in the high one 0 on battery, 1 charging and 2 full. The rest
/// are faults.
fn charge(status: u8) -> Option<Charge> {
    let percent = ((status & 0xf) * 10 + 5).min(100);
    match status >> 4 {
        0 => Some(Charge::exact(percent, false)),
        1 => Some(Charge::exact(percent, true)),
        2 => Some(Charge::exact(100, true)),
        _ => None,
    }
}

fn pad(sticks: [u8; 4], triggers: [u8; 2], buttons: [u8; 3]) -> Pad {
    // Its sticks count down from the top, and XInput's go up.
    let x = |v: u8| (f32::from(v) - 127.5) / 127.5;
    // The D-pad is a direction, clockwise from up; 8 is none.
    let hat = buttons[0] & 0xf;
    let mut all = 0;
    for (on, flag) in [
        (matches!(hat, 7 | 0 | 1), XINPUT_GAMEPAD_DPAD_UP),
        (matches!(hat, 1..=3), XINPUT_GAMEPAD_DPAD_RIGHT),
        (matches!(hat, 3..=5), XINPUT_GAMEPAD_DPAD_DOWN),
        (matches!(hat, 5..=7), XINPUT_GAMEPAD_DPAD_LEFT),
        (buttons[0] & 0x10 != 0, XINPUT_GAMEPAD_X),
        (buttons[0] & 0x20 != 0, XINPUT_GAMEPAD_A),
        (buttons[0] & 0x40 != 0, XINPUT_GAMEPAD_B),
        (buttons[0] & 0x80 != 0, XINPUT_GAMEPAD_Y),
        (buttons[1] & 0x01 != 0, XINPUT_GAMEPAD_LEFT_SHOULDER),
        (buttons[1] & 0x02 != 0, XINPUT_GAMEPAD_RIGHT_SHOULDER),
        (buttons[1] & 0x10 != 0, XINPUT_GAMEPAD_BACK),
        (buttons[1] & 0x20 != 0, XINPUT_GAMEPAD_START),
        (buttons[1] & 0x40 != 0, XINPUT_GAMEPAD_LEFT_THUMB),
        (buttons[1] & 0x80 != 0, XINPUT_GAMEPAD_RIGHT_THUMB),
        (buttons[2] & 0x01 != 0, XINPUT_GAMEPAD_BUTTON_FLAGS(XBOX)),
    ] {
        if on {
            all |= flag.0;
        }
    }
    Pad {
        buttons: all,
        triggers: triggers.map(|t| t > 70),
        sticks: [(x(sticks[0]), -x(sticks[1])), (x(sticks[2]), -x(sticks[3]))],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Left stick up, right stick right, R2, Cross with D-pad up and right, Options, and PS.
    const BODY: [u8; 10] = [0x80, 0x00, 0xff, 0x80, 0x00, 0xff, 0x07, 0x21, 0x28, 0x01];

    fn check(p: Pad) {
        let want = XINPUT_GAMEPAD_A | XINPUT_GAMEPAD_DPAD_UP | XINPUT_GAMEPAD_DPAD_RIGHT | XINPUT_GAMEPAD_START;
        assert_eq!(p.buttons, want.0 | XBOX);
        assert_eq!(p.triggers, [false, true]);
        assert!(p.sticks[0].1 > 0.99 && p.sticks[0].0.abs() < 0.01, "{p:?}");
        assert!(p.sticks[1].0 > 0.99 && p.sticks[1].1.abs() < 0.01, "{p:?}");
    }

    #[test]
    fn every_kind_of_report_reads_the_same() {
        let mut cable = [0u8; 64];
        cable[0] = 0x01;
        cable[1..11].copy_from_slice(&BODY);
        cable[53] = 0x07;
        let (p, c) = parse(&cable, false).unwrap();
        check(p);
        assert_eq!(c, Some(Charge::exact(75, false)));

        let mut full = [0u8; 78];
        full[0] = 0x31;
        full[2..12].copy_from_slice(&BODY);
        full[54] = 0x13;
        let (p, c) = parse(&full, true).unwrap();
        check(p);
        assert_eq!(c, Some(Charge::exact(35, true)));

        // Windows fills the short one up to the length of the longest.
        let mut short = [0u8; 78];
        short[..10].copy_from_slice(&[0x01, 0x80, 0x00, 0xff, 0x80, 0x21, 0x28, 0x01, 0x00, 0xff]);
        let (p, c) = parse(&short, true).unwrap();
        check(p);
        assert_eq!(c, None);
    }

    #[test]
    fn at_rest_nothing_is_pressed() {
        let (p, _) = parse(&[0x01, 0x7d, 0x7e, 0x83, 0x82, 0x08, 0, 0, 0, 0], true).unwrap();
        assert_eq!((p.buttons, p.triggers), (0, [false; 2]));
        assert!(p.sticks.iter().all(|s| s.0.hypot(s.1) < 0.1), "{p:?}");
    }

    #[test]
    fn other_reports_are_left_out() {
        assert!(parse(&[], true).is_none());
        assert!(parse(&[0x01, 0, 0], false).is_none());
        assert!(parse(&[0x31, 0, 0], true).is_none());
        assert!(parse(&[0x02; 78], true).is_none());
        assert_eq!(charge(0x2a), Some(Charge::exact(100, true)));
        assert_eq!(charge(0xf0), None);
    }

    #[test]
    fn it_is_known_by_cable_and_on_bluetooth() {
        let cable = r"\\?\HID#VID_054C&PID_0CE6&MI_03#8&1a2b3c&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let bluetooth = r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid&0002054c_pid&0ce6#9&1a2b3c&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert!(is_dualsense(cable) && !is_bluetooth(cable));
        assert!(is_dualsense(bluetooth) && is_bluetooth(bluetooth));
        assert!(!is_dualsense(r"\\?\hid#vid_045e&pid_0b13&ig_00#8&1a2b3c&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}"));
    }
}
