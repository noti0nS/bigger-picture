//! What Windows says about the field being typed in: whether it is for a password, and when it is
//! another one. Asked on a thread of its own, because a program that is busy answers late or never.
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation, IUIAutomationElement};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Seen {
    /// Which question this answers.
    turn: u32,
    /// Counts up each time it is another field.
    field: u32,
    secret: Option<bool>,
}

pub struct Watch {
    turn: Arc<AtomicU32>,
    seen: Arc<Mutex<Seen>>,
    stop: Arc<AtomicBool>,
    now: Now,
}

/// The field being typed in, as far as is known.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Now {
    turn: u32,
    field: u32,
    plain: bool,
    secret: bool,
}

impl Now {
    /// Takes an answer. Some: it is another field, and whether the last one may be learned from.
    fn hear(&mut self, s: Seen) -> Option<bool> {
        if s.turn < self.turn {
            return None;
        }
        // The first answer is about the field that was there from the start.
        let left = (s.field != self.field && self.field != 0).then_some(self.plain && !self.secret);
        if s.field != self.field {
            *self = Now { turn: self.turn, field: s.field, ..Now::default() };
        }
        // Once a password, always one: a page may show it in the open for a moment.
        match s.secret {
            Some(true) => self.secret = true,
            Some(false) => self.plain = true,
            None => {}
        }
        left
    }
}

impl Watch {
    pub fn new() -> Self {
        let w = Watch { turn: Default::default(), seen: Default::default(), stop: Default::default(), now: Now::default() };
        let (turn, seen, stop) = (w.turn.clone(), w.seen.clone(), w.stop.clone());
        std::thread::spawn(move || {
            crate::sys::init_com();
            let Ok(ask) = (unsafe { CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }) else { return };
            let mut last: Option<IUIAutomationElement> = None;
            let mut field = 0;
            while !stop.load(SeqCst) {
                let asked = turn.load(SeqCst);
                let here = unsafe { ask.GetFocusedElement() }.ok();
                let same = match (&last, &here) {
                    (Some(a), Some(b)) => unsafe { ask.CompareElements(a, b) }.is_ok_and(|s| s.as_bool()),
                    (None, None) => true,
                    _ => false,
                };
                if !same {
                    field += 1;
                }
                let secret = here.as_ref().and_then(|e| unsafe { e.CurrentIsPassword() }.ok()).map(|p| p.as_bool());
                *seen.lock().unwrap_or_else(|e| e.into_inner()) = Seen { turn: asked, field, secret };
                last = here;
                std::thread::sleep(Duration::from_millis(120));
            }
        });
        w
    }

    /// Some: another field is being typed in, and whether the last one may be learned from.
    pub fn moved(&mut self) -> Option<bool> {
        let s = *self.seen.lock().unwrap_or_else(|e| e.into_inner());
        self.now.hear(s)
    }

    pub fn secret(&self) -> bool {
        self.now.secret
    }

    /// Windows has said that it is not for a password.
    pub fn plain(&self) -> bool {
        self.now.plain && !self.now.secret
    }

    /// Enter or Tab: what was known may be about another field from now on.
    pub fn ask_again(&mut self) {
        self.now = Now { turn: self.turn.fetch_add(1, SeqCst) + 1, field: self.now.field, ..Now::default() };
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_is_never_learned() {
        let mut n = Now::default();
        let seen = |turn, field, secret| Seen { turn, field, secret };
        // What was typed before the first answer went to that same field.
        assert_eq!(n.hear(seen(0, 1, Some(false))), None);
        assert!(n.plain);
        assert_eq!(n.hear(seen(0, 1, Some(false))), None);
        // To the password field: the last one was plain.
        assert_eq!(n.hear(seen(0, 2, Some(true))), Some(true));
        assert!(n.secret);
        // "Show password" does not make it plain.
        n.hear(seen(0, 2, Some(false)));
        assert_eq!(n.hear(seen(0, 3, None)), Some(false));
        // An answer from before Enter says nothing about what comes after it.
        n = Now { turn: 4, field: 3, ..Now::default() };
        assert_eq!(n.hear(seen(3, 3, Some(false))), None);
        assert!(!n.plain);
        n.hear(seen(4, 3, Some(false)));
        assert!(n.plain);
    }
}
