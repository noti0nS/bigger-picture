//! What the buttons are called, and drawn as, on the controller in use: A, LB and Xbox, or Cross, L1
//! and PS. The program thinks in the Xbox names, and they change only when shown.
use crate::dualsense;
use crate::keyboard::Pad;
use std::borrow::Cow;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Xbox,
    PlayStation,
}

/// Steam makes up an Xbox controller that repeats what the DualSense does, a little later. For this
/// long after the DualSense, an Xbox one that moves may be that.
const ECHO: Duration = Duration::from_secs(1);

/// Which one was used last.
struct Used {
    kind: Option<Kind>,
    /// When the DualSense last did something.
    at: Option<Instant>,
}

static USED: Mutex<Used> = Mutex::new(Used { kind: None, at: None });
/// Set by `--dualsense`, to look at its buttons without one.
static FORCED: AtomicBool = AtomicBool::new(false);

pub fn force() {
    FORCED.store(true, Relaxed);
}

/// The controller in use. Before any is touched, a DualSense that is connected.
pub fn kind() -> Kind {
    if FORCED.load(Relaxed) {
        return Kind::PlayStation;
    }
    let used = USED.lock().unwrap_or_else(|e| e.into_inner()).kind;
    used.unwrap_or_else(|| if dualsense::connected() { Kind::PlayStation } else { Kind::Xbox })
}

/// Takes note of which one is being used.
pub fn saw(xbox: &[Pad], playstation: &[Pad]) {
    USED.lock().unwrap_or_else(|e| e.into_inner()).step(xbox, playstation, Instant::now());
}

impl Used {
    fn step(&mut self, xbox: &[Pad], playstation: &[Pad], now: Instant) {
        let busy = |all: &[Pad]| all.iter().any(|p| p.buttons != 0 || p.triggers.contains(&true) || p.sticks.iter().any(|s| s.0.hypot(s.1) > 0.5));
        if busy(playstation) {
            *self = Used { kind: Some(Kind::PlayStation), at: Some(now) };
        } else if busy(xbox) && self.at.is_none_or(|t| now.duration_since(t) > ECHO) {
            self.kind = Some(Kind::Xbox);
        }
    }
}

/// The name of a button by itself, as on a key.
pub fn name(xbox: &str) -> &str {
    if kind() == Kind::Xbox { xbox } else { theirs(xbox).unwrap_or(xbox) }
}

fn theirs(xbox: &str) -> Option<&'static str> {
    Some(match xbox {
        "A" => "\u{2715}",
        "B" => "\u{25CB}",
        // The plain square, U+25A1, comes out much smaller than the others in the window.
        "X" => "\u{2610}",
        "Y" => "\u{25B3}",
        "LB" => "L1",
        "RB" => "R1",
        "LT" => "L2",
        "RT" => "R2",
        "LS" => "L",
        "RS" => "R",
        "Xbox" => "PS",
        _ => return None,
    })
}

/// A sentence that names buttons, with the names of the controller in use. Only for sentences where
/// a capital A, B, X or Y on its own is always a button, in every language.
pub fn says(sentence: &str) -> Cow<'_, str> {
    if kind() == Kind::Xbox { Cow::Borrowed(sentence) } else { Cow::Owned(swap(sentence)) }
}

fn swap(sentence: &str) -> String {
    // Letters of Japanese, Korean and Chinese touch the name of a button without being part of it.
    let part = |c: char| c.is_alphanumeric() && c < '\u{1100}';
    let mut out = String::with_capacity(sentence.len());
    let mut rest = sentence;
    while let Some(first) = rest.chars().next() {
        let end = if part(first) { rest.find(|c| !part(c)).unwrap_or(rest.len()) } else { first.len_utf8() };
        let word = &rest[..end];
        out.push_str(theirs(word).unwrap_or(word));
        rest = &rest[end..];
    }
    out
}

/// The lines of a symbol that is drawn and not written, around a point.
pub fn lines(name: &str, x: f32, y: f32, r: f32) -> Option<Vec<Vec<(f32, f32)>>> {
    let at = |points: &[(f32, f32)]| points.iter().map(|p| (x + p.0 * r, y + p.1 * r)).collect::<Vec<_>>();
    Some(match name {
        "\u{2715}" => vec![at(&[(-0.8, -0.8), (0.8, 0.8)]), at(&[(-0.8, 0.8), (0.8, -0.8)])],
        "\u{25CB}" => vec![at(&(0..=40).map(|i| (i as f32 / 40.0 * std::f32::consts::TAU).sin_cos()).collect::<Vec<_>>())],
        // They start in the middle of a side, so every corner is a joint.
        "\u{2610}" => vec![at(&[(0.0, -0.85), (0.85, -0.85), (0.85, 0.85), (-0.85, 0.85), (-0.85, -0.85), (0.0, -0.85)])],
        "\u{25B3}" => vec![at(&[(0.0, 0.65), (1.0, 0.65), (0.0, -1.05), (-1.0, 0.65), (0.0, 0.65)])],
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_one_in_use_gives_the_names() {
        let (rest, press) = ([Pad::default()], [Pad { buttons: 1, ..Default::default() }]);
        let start = Instant::now();
        let mut u = Used { kind: None, at: None };
        let mut go = |ms, xbox: &[Pad], ps: &[Pad]| {
            u.step(xbox, ps, start + Duration::from_millis(ms));
            u.kind
        };
        assert_eq!(go(0, &rest, &rest), None);
        assert_eq!(go(10, &rest, &press), Some(Kind::PlayStation));
        // Steam's own copy of it, at the same time and a little later.
        assert_eq!(go(20, &press, &press), Some(Kind::PlayStation));
        assert_eq!(go(60, &press, &rest), Some(Kind::PlayStation));
        // A real one, picked up later. Turning the DualSense off changes nothing until then.
        assert_eq!(go(5000, &rest, &[]), Some(Kind::PlayStation));
        assert_eq!(go(5100, &press, &[]), Some(Kind::Xbox));
        assert_eq!(go(5200, &press, &press), Some(Kind::PlayStation));
    }

    /// With a DualSense connected, it is the one shown before any button is pressed.
    #[test]
    #[ignore]
    fn a_connected_dualsense_is_found() {
        dualsense::start();
        std::thread::sleep(Duration::from_secs(1));
        assert!(dualsense::connected() && !dualsense::pads().is_empty(), "no DualSense answers");
        crate::keyboard::read_pad();
        assert_eq!(kind(), Kind::PlayStation);
    }

    #[test]
    fn only_the_buttons_change() {
        assert_eq!(swap("Xbox + D-pad, B, LT or a right stick press"), "PS + D-pad, ○, L2 or a right stick press");
        assert_eq!(swap("Abra com Y na área de trabalho. Big Picture, R3"), "Abra com △ na área de trabalho. Big Picture, R3");
        assert_eq!(swap("終わったらA、取り消しはB"), "終わったら✕、取り消しは○");
        assert_eq!(swap("LB를 누른 채 Xbox 버튼"), "L1를 누른 채 PS 버튼");
        assert_eq!(swap("Xbox + {name}: À B'"), "PS + {name}: À ○'");
    }
}
