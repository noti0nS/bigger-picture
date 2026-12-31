//! The floating keyboard for a controller. Each stick points at a key on its own half and the
//! trigger on that side types it, so both thumbs stay where they are.
//!
//! It never takes focus: text goes to whatever window was in front. Steam also turns the controller
//! into a mouse on the desktop, so while this is open the input Steam makes up is dropped.
use crate::config::{KeyboardLook, Typing};
use crate::field::Watch;
use crate::i18n::t;
use crate::overlay::{bitmap, pump, rect, rgba};
use crate::voice::{self, Dictation};
use crate::{dualsense, glyph, note, suggest, sys};
use std::cell::RefCell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Threading::{GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Input::XboxController::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, Result, w};

static OPEN: AtomicBool = AtomicBool::new(false);
static CLOSE: AtomicBool = AtomicBool::new(false);
/// Marks the keys we send, so our own hook lets them through.
const OURS: usize = 0x7476_6d64;

pub fn is_open() -> bool {
    OPEN.load(SeqCst)
}

/// How it looks, from the settings.
static LOOK: Mutex<KeyboardLook> = Mutex::new(KeyboardLook { opacity: 80, size: 1.0, place: None });
/// Moved or resized with the controller, for the settings to keep.
static MOVED: Mutex<Option<KeyboardLook>> = Mutex::new(None);

pub fn set_look(l: KeyboardLook) {
    *LOOK.lock().unwrap_or_else(|e| e.into_inner()) = l.sane();
}

/// How it helps with the typing, from the settings.
static TYPING: Mutex<Typing> = Mutex::new(Typing::USUAL);

pub fn set_typing(t: Typing) {
    *TYPING.lock().unwrap_or_else(|e| e.into_inner()) = t;
}

fn typing() -> Typing {
    TYPING.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn look() -> KeyboardLook {
    *LOOK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Moved or resized with the controller: it opens there from now on, and the settings keep it.
fn remember(placed: KeyboardLook) {
    let mut look = LOOK.lock().unwrap_or_else(|e| e.into_inner());
    *look = KeyboardLook { opacity: look.opacity, ..placed }.sane();
    *MOVED.lock().unwrap_or_else(|e| e.into_inner()) = Some(*look);
}

/// Where the controller put it, once, after it was moved or resized.
pub fn take_moved() -> Option<KeyboardLook> {
    MOVED.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Opens the keyboard, or closes it when it is open.
pub fn toggle() {
    if OPEN.swap(true, SeqCst) {
        CLOSE.store(true, SeqCst);
        return;
    }
    CLOSE.store(false, SeqCst);
    std::thread::spawn(|| {
        if sys::big_picture().is_some_and(|h| unsafe { GetForegroundWindow() } == h) {
            note::show(t("Use Steam's keyboard in Big Picture").into());
        } else if let Some(pad) = read_pad() {
            if unsafe { run(pad) }.is_err() {
                note::show(t("The keyboard could not open").into());
            }
        } else {
            note::show(t("Turn on your controller first").into());
        }
        OPEN.store(false, SeqCst);
    });
}

// ---------- Keys ----------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Layer {
    Letters,
    Symbols,
    Accents,
}

/// Five columns on each half; the middle key of each half is where a resting stick points.
fn rows(layer: Layer) -> [&'static str; 3] {
    match layer {
        Layer::Letters => ["qwertyuiop", "asdfghjkl'", "zxcvbnm,.?"],
        Layer::Symbols => ["1234567890", "@#$%&-_()/", "+=*\\|:;!\"~"],
        Layer::Accents => ["áàâãäóòôõö", "éèêëçúùûüñ", "íìîïºª€£¿¡"],
    }
}

fn key(layer: Layer, shift: bool, side: usize, at: (usize, usize)) -> char {
    let c = rows(layer)[at.1].chars().nth(side * 5 + at.0).unwrap_or(' ');
    if shift { c.to_uppercase().next().unwrap_or(c) } else { c }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Shift {
    Off,
    Once,
    Lock,
}

/// The Xbox button, which the documented XInput call leaves out.
pub const XBOX: u16 = 0x0400;

#[repr(C)]
#[derive(Default)]
struct FullState {
    state: XINPUT_STATE,
    reserved: u32,
}
#[link(name = "xinput1_4", kind = "raw-dylib")]
unsafe extern "system" {
    /// Same as `XInputGetState`, with the Xbox button.
    #[link_ordinal(100)]
    fn xinput_get_state_ex(index: u32, state: *mut FullState) -> u32;
}
/// The places with a controller, and when the empty ones were last asked about: asking an empty
/// place is slow, so that happens once a second.
static FOUND: Mutex<(u8, Option<Instant>)> = Mutex::new((0, None));

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Pad {
    pub buttons: u16,
    pub triggers: [bool; 2],
    pub sticks: [(f32, f32); 2],
}

pub fn read_pad() -> Option<Pad> {
    // `TV_MODE_TEST_PAD` names a file standing in for the controller: buttons lt rt lx ly rx ry.
    if let Ok(path) = std::env::var("TV_MODE_TEST_PAD") {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let v: Vec<f32> = text.split_whitespace().filter_map(|s| s.parse().ok()).collect();
        let at = |i: usize| v.get(i).copied().unwrap_or(0.0);
        return Some(Pad { buttons: at(0) as u16, triggers: [at(1) > 0.3, at(2) > 0.3], sticks: [(at(3), at(4)), (at(5), at(6))] });
    }
    let mut found = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    let scan = found.1.is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
    if scan {
        found.1 = Some(Instant::now());
    }
    let mut pads = Vec::new();
    for i in 0..4u32 {
        let bit = 1u8 << i;
        if !scan && found.0 & bit == 0 {
            continue;
        }
        let mut s = FullState::default();
        if unsafe { xinput_get_state_ex(i, &mut s) } != 0 {
            found.0 &= !bit;
            continue;
        }
        found.0 |= bit;
        let g = s.state.Gamepad;
        let f = |v: i16| f32::from(v) / 32767.0;
        pads.push(Pad {
            buttons: g.wButtons.0,
            triggers: [g.bLeftTrigger > 70, g.bRightTrigger > 70],
            sticks: [(f(g.sThumbLX), f(g.sThumbLY)), (f(g.sThumbRX), f(g.sThumbRY))],
        });
    }
    let others = dualsense::pads();
    glyph::saw(&pads, &others);
    pads.extend(others);
    combine(&pads)
}

/// Every connected controller counts, so the one in your hand works when another is also plugged in.
fn combine(pads: &[Pad]) -> Option<Pad> {
    let far = |s: (f32, f32)| s.0 * s.0 + s.1 * s.1;
    let mut all = *pads.first()?;
    for p in &pads[1..] {
        all.buttons |= p.buttons;
        for i in 0..2 {
            all.triggers[i] |= p.triggers[i];
            if far(p.sticks[i]) > far(all.sticks[i]) {
                all.sticks[i] = p.sticks[i];
            }
        }
    }
    Some(all)
}

/// The key a stick points at. `was` is the current key, which holds on a little past its edge so
/// the choice does not flicker.
fn aim((x, y): (f32, f32), was: (usize, usize)) -> (usize, usize) {
    let r = x.hypot(y).min(1.0);
    if r < 0.22 {
        return (2, 1);
    }
    // Sticks move in a circle and the keys fill a rectangle: stretch it so corners are reachable.
    let stretch = r / x.abs().max(y.abs());
    let (x, y) = (x / x.hypot(y) * r * stretch.min(1.42), y / x.hypot(y) * r * stretch.min(1.42));
    let step = |v: f32, edges: &[f32], was: usize| {
        let at = edges.iter().filter(|e| v > **e).count();
        match (at, was) {
            (a, w) if a == w + 1 && v < edges[w] + 0.06 => w,
            (a, w) if a + 1 == w && v > edges[a] - 0.06 => w,
            (a, _) => a,
        }
    };
    (step(x, &[-0.78, -0.28, 0.28, 0.78], was.0), step(-y, &[-0.42, 0.42], was.1))
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Act {
    Type(char),
    Press(VIRTUAL_KEY),
    /// Move by so many pixels and grow by so many times, while adjusting.
    Adjust { dx: f32, dy: f32, grow: f32 },
    /// Done adjusting: keep where it is.
    Placed,
    /// Put this suggestion in.
    Use(usize),
    /// Start listening.
    Listen,
    /// Enough said: write it down.
    Said,
    /// Stop listening, and forget it.
    Hush,
    Close,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hearing {
    Off,
    Listening,
    Writing,
}

/// Pixels a second with a stick pushed all the way, and how fast the size changes.
const MOVE_SPEED: f32 = 1500.0;
const GROW_SPEED: f32 = 0.8;

/// A stick's push, with a dead middle and a gentle start for small moves.
fn push(v: f32) -> f32 {
    let a = v.abs();
    if a < 0.2 { 0.0 } else { ((a - 0.2) / 0.8).min(1.0).powi(2) * v.signum() }
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct State {
    layer: Layer,
    shift: Shift,
    at: [(usize, usize); 2],
    /// Triggers held down, to show the key pressed.
    down: [bool; 2],
    /// The sticks move and resize the keyboard instead of choosing keys.
    adjust: bool,
    /// How many words are offered above the keys, and the one chosen with the D-pad.
    offers: usize,
    pick: Option<usize>,
    /// Dictation is turned on in the settings.
    mic: bool,
    hearing: Hearing,
    /// Windows says that the field is for a password.
    secret: bool,
}

impl State {
    fn new() -> Self {
        State { layer: Layer::Letters, shift: Shift::Off, at: [(2, 1); 2], down: [false; 2], adjust: false, offers: 0, pick: None, mic: false, hearing: Hearing::Off, secret: false }
    }
}

/// Buttons that send a key, and repeat it while held.
const REPEAT: [(XINPUT_GAMEPAD_BUTTON_FLAGS, VIRTUAL_KEY); 8] = [
    (XINPUT_GAMEPAD_A, VK_SPACE),
    (XINPUT_GAMEPAD_X, VK_BACK),
    (XINPUT_GAMEPAD_START, VK_RETURN),
    (XINPUT_GAMEPAD_BACK, VK_TAB),
    (XINPUT_GAMEPAD_DPAD_LEFT, VK_LEFT),
    (XINPUT_GAMEPAD_DPAD_RIGHT, VK_RIGHT),
    (XINPUT_GAMEPAD_DPAD_UP, VK_UP),
    (XINPUT_GAMEPAD_DPAD_DOWN, VK_DOWN),
];
const FIRST_REPEAT: Duration = Duration::from_millis(420);
const NEXT_REPEAT: Duration = Duration::from_millis(55);

struct Keys {
    state: State,
    was: Pad,
    held: Option<(u16, VIRTUAL_KEY, Instant)>,
    last: Option<Instant>,
}

impl Keys {
    /// Anything already held (like the button that opened us) counts only after it is let go.
    fn new(pad: Pad) -> Self {
        Keys { state: State::new(), was: pad, held: None, last: None }
    }

    fn step(&mut self, pad: Pad, now: Instant) -> Vec<Act> {
        let mut acts = Vec::new();
        let was = std::mem::replace(&mut self.was, pad);
        let dt = self.last.map_or(0.0, |l| now.saturating_duration_since(l).as_secs_f32().min(0.05));
        self.last = Some(now);
        let s = &mut self.state;
        let pressed = |b: XINPUT_GAMEPAD_BUTTON_FLAGS| pad.buttons & b.0 != 0 && was.buttons & b.0 == 0;
        let released = |b: XINPUT_GAMEPAD_BUTTON_FLAGS| was.buttons & b.0 != 0 && pad.buttons & b.0 == 0;

        // While it listens there is only "done" and "cancel".
        if s.hearing != Hearing::Off {
            s.down = [false; 2];
            self.held = None;
            if released(XINPUT_GAMEPAD_B) {
                acts.push(Act::Hush);
            } else if s.hearing == Hearing::Listening && (pressed(XINPUT_GAMEPAD_A) || pressed(XINPUT_GAMEPAD_LEFT_THUMB)) {
                acts.push(Act::Said);
            }
            return acts;
        }

        // The right stick pressed in: move and resize with the sticks, until it is pressed again.
        if pressed(XINPUT_GAMEPAD_RIGHT_THUMB) {
            s.adjust = !s.adjust;
            s.down = [false; 2];
            s.pick = None;
            self.held = None;
            if !s.adjust {
                acts.push(Act::Placed);
            }
            return acts;
        }
        if s.adjust {
            // B on release, like closing, so Steam is done with it before it counts again.
            if pressed(XINPUT_GAMEPAD_A) || released(XINPUT_GAMEPAD_B) {
                s.adjust = false;
                acts.push(Act::Placed);
                return acts;
            }
            let (dx, dy) = (push(pad.sticks[0].0) * MOVE_SPEED * dt, -push(pad.sticks[0].1) * MOVE_SPEED * dt);
            let grow = (push(pad.sticks[1].1) * GROW_SPEED * dt).exp();
            if dx != 0.0 || dy != 0.0 || grow != 1.0 {
                acts.push(Act::Adjust { dx, dy, grow });
            }
            return acts;
        }

        if pressed(XINPUT_GAMEPAD_LEFT_THUMB) && s.mic && !s.secret {
            s.pick = None;
            self.held = None;
            acts.push(Act::Listen);
            return acts;
        }
        // Up to the words offered, along them, and back down. With none, the D-pad moves the text cursor.
        s.pick = s.pick.filter(|i| *i < s.offers);
        let picking = s.pick;
        if let Some(i) = picking {
            if pressed(XINPUT_GAMEPAD_DPAD_LEFT) {
                s.pick = Some(i.saturating_sub(1));
            } else if pressed(XINPUT_GAMEPAD_DPAD_RIGHT) {
                s.pick = Some((i + 1).min(s.offers - 1));
            } else if pressed(XINPUT_GAMEPAD_DPAD_DOWN) {
                s.pick = None;
            } else if pressed(XINPUT_GAMEPAD_A) {
                s.pick = None;
                acts.push(Act::Use(i));
            }
        } else if pressed(XINPUT_GAMEPAD_DPAD_UP) && s.offers > 0 {
            s.pick = Some(0);
        }
        let taken = picking.is_some() || s.pick.is_some();

        for (button, layer) in [(XINPUT_GAMEPAD_LEFT_SHOULDER, Layer::Accents), (XINPUT_GAMEPAD_RIGHT_SHOULDER, Layer::Symbols)] {
            if pressed(button) {
                s.layer = if s.layer == layer { Layer::Letters } else { layer };
            }
        }
        if pressed(XINPUT_GAMEPAD_Y) {
            s.shift = match s.shift {
                Shift::Off => Shift::Once,
                Shift::Once => Shift::Lock,
                Shift::Lock => Shift::Off,
            };
        }
        for side in 0..2 {
            // A pulled trigger tends to nudge the stick: hold the key until it is let go.
            if !(pad.triggers[side] && was.triggers[side]) {
                s.at[side] = aim(pad.sticks[side], s.at[side]);
            }
            s.down[side] = pad.triggers[side];
            if pad.triggers[side] && !was.triggers[side] {
                s.pick = None;
                acts.push(Act::Type(key(s.layer, s.shift != Shift::Off, side, s.at[side])));
                if s.shift == Shift::Once {
                    s.shift = Shift::Off;
                }
            }
        }
        for (button, vk) in REPEAT {
            // A and the D-pad belong to the words offered while one is chosen.
            let for_words = taken && (button == XINPUT_GAMEPAD_A || [VK_LEFT, VK_RIGHT, VK_UP, VK_DOWN].contains(&vk));
            if pressed(button) && !for_words {
                s.pick = None;
                acts.push(Act::Press(vk));
                self.held = Some((button.0, vk, now + FIRST_REPEAT));
            }
        }
        if let Some((button, vk, at)) = self.held {
            if pad.buttons & button == 0 {
                self.held = None;
            } else if now >= at {
                acts.push(Act::Press(vk));
                self.held = Some((button, vk, now + NEXT_REPEAT));
            }
        }
        // On release, so Steam's own use of B is over before we stop blocking it.
        if was.buttons & XINPUT_GAMEPAD_B.0 != 0 && pad.buttons & XINPUT_GAMEPAD_B.0 == 0 {
            acts.push(Act::Close);
        }
        acts
    }
}

fn input(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: OURS } },
    }
}

fn press(vk: VIRTUAL_KEY) -> [INPUT; 2] {
    let arrow = [VK_LEFT, VK_RIGHT, VK_UP, VK_DOWN].contains(&vk);
    let extra = if arrow { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) };
    [input(vk, 0, extra), input(vk, 0, extra | KEYEVENTF_KEYUP)]
}

fn send_key(vk: VIRTUAL_KEY) {
    unsafe { SendInput(&press(vk), size_of::<INPUT>() as i32) };
}

/// Takes back so many characters and types these.
fn send_text(erase: usize, text: &str) {
    let mut all: Vec<INPUT> = (0..erase).flat_map(|_| press(VK_BACK)).collect();
    for unit in text.encode_utf16() {
        all.push(input(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE));
        all.push(input(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
    }
    unsafe { SendInput(&all, size_of::<INPUT>() as i32) };
}

// ---------- Keeping Steam's mouse and keys out ----------

/// Decides what gets past while the keyboard is open. Letting go counts as much as pressing: Windows
/// opens the context menu when the right button comes up, even if it never saw it go down.
struct Gate {
    /// Keys and mouse buttons already down when we opened. Their release passes, so none is left stuck.
    held: [bool; 256],
}

impl Gate {
    fn new() -> Self {
        let mut held: [bool; 256] = std::array::from_fn(|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0);
        // With the mouse buttons swapped, the state and the messages may name them differently.
        if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0 {
            let either = held[VK_LBUTTON.0 as usize] || held[VK_RBUTTON.0 as usize];
            held[VK_LBUTTON.0 as usize] = either;
            held[VK_RBUTTON.0 as usize] = either;
        }
        Gate { held }
    }

    fn passes(&mut self, vk: usize, up: bool, made_up: bool) -> bool {
        let was_held = up && self.held.get_mut(vk).is_some_and(std::mem::take);
        !made_up || was_held
    }
}

thread_local! {
    /// Lives on the thread that has the hooks, the only one Windows calls them on.
    static GATE: RefCell<Option<Gate>> = const { RefCell::new(None) };
}

fn passes(vk: usize, up: bool, made_up: bool) -> bool {
    GATE.with_borrow_mut(|g| g.as_mut().is_none_or(|g| g.passes(vk, up, made_up)))
}

unsafe extern "system" fn key_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 {
            let k = &*(lp.0 as *const KBDLLHOOKSTRUCT);
            let ours = k.dwExtraInfo == OURS;
            if !ours && !passes(k.vkCode as usize, k.flags.contains(LLKHF_UP), k.flags.contains(LLKHF_INJECTED)) {
                return LRESULT(1);
            }
        }
        CallNextHookEx(None, code, wp, lp)
    }
}

unsafe extern "system" fn mouse_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 {
            let m = &*(lp.0 as *const MSLLHOOKSTRUCT);
            let released = match wp.0 as u32 {
                WM_LBUTTONUP => Some(VK_LBUTTON),
                WM_RBUTTONUP => Some(VK_RBUTTON),
                WM_MBUTTONUP => Some(VK_MBUTTON),
                WM_XBUTTONUP if m.mouseData >> 16 == 1 => Some(VK_XBUTTON1),
                WM_XBUTTONUP => Some(VK_XBUTTON2),
                _ => None,
            };
            let vk = released.map_or(0, |vk| vk.0 as usize);
            if !passes(vk, released.is_some(), m.flags & LLMHF_INJECTED != 0) {
                return LRESULT(1);
            }
        }
        CallNextHookEx(None, code, wp, lp)
    }
}

/// The hooks, on a thread that does nothing else: Windows lets input through, and in time removes
/// the hook, when the answer is late, and drawing or asking for controllers can take a while.
pub struct Hooks {
    thread: Option<std::thread::JoinHandle<()>>,
    id: u32,
}

impl Hooks {
    pub fn new() -> Result<Self> {
        let (ready, started) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            let mut m = MSG::default();
            // Makes the message queue, so the request to stop has somewhere to go.
            let _ = PeekMessageW(&mut m, None, 0, 0, PM_NOREMOVE);
            let keys = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), None, 0);
            let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0);
            // After hooking and before the first message, so nothing changes in between.
            GATE.set(Some(Gate::new()));
            let failed = keys.as_ref().err().or(mouse.as_ref().err()).cloned();
            let ok = failed.is_none();
            let _ = ready.send(failed.map_or(Ok(GetCurrentThreadId()), Err));
            while ok && GetMessageW(&mut m, None, 0, 0).0 > 0 {}
            for h in [keys, mouse].into_iter().flatten() {
                let _ = UnhookWindowsHookEx(h);
            }
        });
        let id = started.recv().unwrap_or_else(|_| Err(E_FAIL.into()))?;
        Ok(Hooks { thread: Some(thread), id })
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        let _ = unsafe { PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ---------- The window ----------

unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, msg, wp, lp) }
}

/// How often the picture of what is heard moves.
const FRAME: Duration = Duration::from_millis(45);

unsafe fn run(pad: Pad) -> Result<()> {
    unsafe {
        // Before anything else: a trigger pulled while the window is being made would click.
        let _hooks = Hooks::new()?;
        let mut view = View::new(look())?;
        let mut keys = Keys::new(pad);
        let mut field = Watch::new();
        let mut text = suggest::Typing::default();
        let mut shown = Shown::default();
        let mut dictation: Option<Dictation> = None;
        let mut frame = Instant::now();
        let mut first = true;
        let mut missing: Option<Instant> = None;
        let mut kind = glyph::kind();
        'open: while !CLOSE.load(SeqCst) {
            if !first {
                MsgWaitForMultipleObjects(None, false, 8, QS_ALLINPUT);
                pump();
            }
            let Some(pad) = read_pad() else {
                // A controller that switched itself off would leave the keyboard stuck open.
                if missing.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(3) {
                    break;
                }
                continue;
            };
            missing = None;
            let set = typing();
            let language = crate::i18n::typed(&set.language);
            let before = keys.state;
            let mut redraw = first || view.opacity != look().opacity || kind != glyph::kind();
            kind = glyph::kind();
            if let Some(plain) = field.moved() {
                text.leave(plain && set.learn);
            }
            keys.state.secret = field.secret();
            keys.state.mic = set.voice;
            if field.secret() {
                // Not even kept to offer the next word. Nothing is listened to, either.
                text.leave(false);
                dictation = None;
            }
            for act in keys.step(pad, Instant::now()) {
                match act {
                    Act::Close => break 'open,
                    Act::Adjust { dx, dy, grow } => redraw |= view.adjust(dx, dy, grow)?,
                    Act::Placed => remember(view.look()),
                    Act::Type(c) => {
                        let close_up = text.typed(c);
                        send_text(usize::from(close_up), c.encode_utf8(&mut [0; 4]));
                    }
                    Act::Press(vk) => {
                        match vk {
                            VK_SPACE => {
                                text.typed(' ');
                            }
                            VK_BACK => text.erased(),
                            // On to another field, perhaps, or another place in this one.
                            _ => text.leave(set.learn && field.plain()),
                        }
                        if vk == VK_RETURN || vk == VK_TAB {
                            field.ask_again();
                        }
                        send_key(vk);
                    }
                    Act::Use(i) => {
                        if let Some(word) = shown.offers.get(i) {
                            let put = text.used(word);
                            send_text(put.erase, &put.text);
                        }
                    }
                    Act::Listen if voice::status(set.voice_model) == voice::Status::Ready => {
                        shown.heard = [0.0; BARS];
                        dictation = Some(Dictation::start(set.voice_model, language));
                    }
                    Act::Listen => note::tell(note::Note::new(note::Icon::None, t("Dictation is not ready yet"), t("Bigger Picture shows how it is going, in Settings, Keyboard"))),
                    Act::Said => {
                        if let Some(d) = &dictation {
                            d.done();
                        }
                    }
                    Act::Hush => dictation = None,
                }
            }
            if let Some(answer) = dictation.as_ref().and_then(Dictation::answer) {
                dictation = None;
                match answer {
                    Ok(said) if said.is_empty() => note::show(t("Nothing was heard").into()),
                    Ok(said) => {
                        let said = if text.needs_space() { format!(" {said}") } else { said };
                        send_text(0, &said);
                        text.said(&said);
                    }
                    Err(why) => note::show(why),
                }
            }
            keys.state.hearing = match &dictation {
                None => Hearing::Off,
                Some(d) if d.is_writing() => Hearing::Writing,
                Some(_) => Hearing::Listening,
            };
            if let Some(d) = &dictation
                && frame.elapsed() >= FRAME
            {
                frame = Instant::now();
                shown.heard.rotate_left(1);
                shown.heard[BARS - 1] = if d.is_writing() { 0.0 } else { d.loudness() };
                redraw = true;
            }
            let offers = if set.suggest && !field.secret() && dictation.is_none() { text.offers(language) } else { Vec::new() };
            if offers != shown.offers {
                keys.state.offers = offers.len();
                keys.state.pick = keys.state.pick.filter(|i| *i < offers.len());
                shown.offers = offers;
                redraw = true;
            }
            if keys.state != before || redraw {
                view.draw(&keys.state, &shown)?;
            }
            if std::mem::take(&mut first) {
                let _ = ShowWindow(view.window, SW_SHOWNOACTIVATE);
            }
        }
        text.leave(typing().learn && field.plain());
        if keys.state.adjust {
            remember(view.look());
        }
        let _ = ShowWindow(view.window, SW_HIDE);
        let_go();
        Ok(())
    }
}

/// Steam reads the same buttons a moment apart: wait until every button is let go and Steam is done
/// with it, but not for ever if one is stuck. The hooks go only after this.
pub fn let_go() {
    let closed = Instant::now();
    let mut free = closed;
    while free.elapsed() < Duration::from_millis(200) && closed.elapsed() < Duration::from_secs(3) {
        crate::overlay::rest(10);
        if read_pad().is_some_and(|p| p.buttons != 0 || p.triggers != [false; 2]) {
            free = Instant::now();
        }
    }
}

/// The places that had an XInput controller when last looked at.
pub fn connected() -> Vec<u32> {
    let found = FOUND.lock().unwrap_or_else(|e| e.into_inner()).0;
    (0..4u32).filter(|i| found & 1 << i != 0).collect()
}

const WIDTH: f32 = 1060.0;
const HEIGHT: f32 = 386.0;
const PAD: f32 = 24.0;
/// The words offered, above the keys.
const STRIP: f32 = 20.0;
const STRIP_H: f32 = 52.0;
const KEYS: f32 = STRIP + STRIP_H + 12.0;
/// The buttons, below them.
const FOOT: f32 = KEYS + 3.0 * (KEY_H + GAP) + 4.0;
const FOOT_H: f32 = 56.0;
const GAP: f32 = 8.0;
/// Between the halves.
const SPLIT: f32 = 44.0;
const KEY_H: f32 = 66.0;

/// How many bars show what is heard.
const BARS: usize = 56;

/// What is drawn besides the state of the keys.
struct Shown {
    offers: Vec<String>,
    /// How loud it was, the latest last.
    heard: [f32; BARS],
}

impl Default for Shown {
    fn default() -> Self {
        Shown { offers: Vec::new(), heard: [0.0; BARS] }
    }
}

struct View {
    window: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    bits: *mut u8,
    target: ID2D1DCRenderTarget,
    key_font: IDWriteTextFormat,
    small: IDWriteTextFormat,
    /// What to do while it is being moved: more than one line when it has to.
    message: IDWriteTextFormat,
    write: IDWriteFactory,
    size: SIZE,
    origin: POINT,
    scale: f32,
    /// The working area of the screen it is on, and its scale there at normal size.
    area: RECT,
    base: f32,
    pub opacity: u8,
}

impl Drop for View {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.window);
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bitmap.into());
        }
    }
}

const AMBER: u32 = 0xffb45c;
const INK: u32 = 0xededef;
const DARK: u32 = 0x1a1108;

fn work_area(monitor: HMONITOR) -> RECT {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let _ = unsafe { GetMonitorInfoW(monitor, &mut info) };
    info.rcWork
}

/// The scale at normal size: about a third of the screen's height.
fn base_scale(area: RECT) -> f32 {
    let (aw, ah) = ((area.right - area.left) as f32, (area.bottom - area.top) as f32);
    (ah / 1040.0).min(aw * 0.94 / WIDTH)
}

/// A scale that still fits on the screen.
fn fit(area: RECT, scale: f32) -> f32 {
    let (aw, ah) = ((area.right - area.left) as f32, (area.bottom - area.top) as f32);
    scale.min(aw / WIDTH).min(ah * 0.9 / HEIGHT)
}

/// Keeps it whole on the screen.
fn inside(area: RECT, at: POINT, size: SIZE) -> POINT {
    POINT {
        x: at.x.min(area.right - size.cx).max(area.left),
        y: at.y.min(area.bottom - size.cy).max(area.top),
    }
}

impl View {
    unsafe fn new(look: KeyboardLook) -> Result<Self> {
        unsafe {
            // On the screen that has the window being typed in; low and centred unless moved.
            let area = work_area(MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY));
            let base = base_scale(area);
            let scale = fit(area, base * look.size);
            let size = SIZE { cx: (WIDTH * scale) as i32, cy: (HEIGHT * scale) as i32 };
            let (aw, ah) = ((area.right - area.left) as f32, (area.bottom - area.top) as f32);
            let origin = match look.place {
                Some((fx, fy)) => POINT {
                    x: area.left + (fx * aw) as i32 - size.cx / 2,
                    y: area.top + (fy * ah) as i32 - size.cy / 2,
                },
                None => POINT { x: area.left + (area.right - area.left - size.cx) / 2, y: area.bottom - size.cy - (28.0 * scale) as i32 },
            };
            let origin = inside(area, origin, size);

            let class = w!("TVModeKeyboard");
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), lpszClassName: class, ..Default::default() });
            let style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT;
            let window = CreateWindowExW(style, class, w!("Bigger Picture keyboard"), WS_POPUP, origin.x, origin.y, size.cx, size.cy, None, None, None, None)?;

            let dc = CreateCompatibleDC(None);
            let (bitmap, bits) = bitmap(dc, size)?;

            // Drawn by the processor: it changes only when a stick moves to another key.
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let target = factory.CreateDCRenderTarget(&D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0 * scale,
                dpiY: 96.0 * scale,
                ..Default::default()
            })?;
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);

            let write: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let font = |size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT| -> Result<IDWriteTextFormat> {
                let f = write.CreateTextFormat(w!("Segoe UI"), None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, &HSTRING::from(crate::i18n::code()))?;
                f.SetTextAlignment(align)?;
                f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                Ok(f)
            };
            let key_font = font(27.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER)?;
            let small = font(14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER)?;
            let message = font(27.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER)?;
            message.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
            Ok(View { window, dc, bitmap, bits, target, key_font, small, message, write, size, origin, scale, area, base, opacity: look.opacity })
        }
    }

    /// Moves it, and resizes it around its middle. Says whether it has to be drawn again.
    unsafe fn adjust(&mut self, dx: f32, dy: f32, grow: f32) -> Result<bool> {
        unsafe {
            let middle = POINT {
                x: self.origin.x + self.size.cx / 2 + dx.round() as i32,
                y: self.origin.y + self.size.cy / 2 + dy.round() as i32,
            };
            // It may cross to another screen.
            self.area = work_area(MonitorFromPoint(middle, MONITOR_DEFAULTTONEAREST));
            self.base = base_scale(self.area);
            let low = self.base * KeyboardLook::SIZE.start();
            let scale = fit(self.area, (self.scale * grow).clamp(low, self.base * KeyboardLook::SIZE.end()));
            let resized = (scale - self.scale).abs() > f32::EPSILON;
            if resized {
                self.scale = scale;
                self.size = SIZE { cx: (WIDTH * scale) as i32, cy: (HEIGHT * scale) as i32 };
                let old = self.bitmap;
                (self.bitmap, self.bits) = bitmap(self.dc, self.size)?;
                let _ = DeleteObject(old.into());
                self.target.SetDpi(96.0 * scale, 96.0 * scale);
            }
            self.origin = inside(self.area, POINT { x: middle.x - self.size.cx / 2, y: middle.y - self.size.cy / 2 }, self.size);
            if !resized {
                self.present()?;
            }
            Ok(resized)
        }
    }

    /// Where it is and how big, as the settings keep it.
    fn look(&self) -> KeyboardLook {
        let a = self.area;
        let (aw, ah) = ((a.right - a.left).max(1) as f32, (a.bottom - a.top).max(1) as f32);
        let fx = (self.origin.x + self.size.cx / 2 - a.left) as f32 / aw;
        let fy = (self.origin.y + self.size.cy / 2 - a.top) as f32 / ah;
        KeyboardLook { opacity: self.opacity, size: self.scale / self.base, place: Some((fx, fy)) }.sane()
    }

    /// Puts what was drawn on the screen, where it is now, as see-through as the settings say.
    unsafe fn present(&self) -> Result<()> {
        unsafe {
            let alpha = (u32::from(self.opacity) * 255 / 100) as u8;
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 };
            UpdateLayeredWindow(self.window, None, Some(&self.origin), Some(&self.size), Some(self.dc), Some(&POINT::default()), COLORREF(0), Some(&blend), ULW_ALPHA)
        }
    }

    unsafe fn fill(&self, r: D2D_RECT_F, radius: f32, c: D2D1_COLOR_F) -> Result<()> {
        unsafe {
            let b = self.target.CreateSolidColorBrush(&c, None)?;
            self.target.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius }, &b);
            Ok(())
        }
    }

    unsafe fn outline(&self, r: D2D_RECT_F, radius: f32, c: D2D1_COLOR_F) -> Result<()> {
        unsafe {
            let b = self.target.CreateSolidColorBrush(&c, None)?;
            self.target.DrawRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius }, &b, 1.0, None);
            Ok(())
        }
    }

    unsafe fn text(&self, s: &str, font: &IDWriteTextFormat, r: D2D_RECT_F, c: D2D1_COLOR_F) -> Result<()> {
        unsafe {
            let b = self.target.CreateSolidColorBrush(&c, None)?;
            let s: Vec<u16> = s.encode_utf16().collect();
            self.target.DrawText(&s, font, &r, &b, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
            Ok(())
        }
    }

    /// One line, in smaller letters when it would not fit. Says how wide it came out.
    unsafe fn line(&self, s: &str, r: D2D_RECT_F, size: f32, weight: DWRITE_FONT_WEIGHT, middle: bool, c: D2D1_COLOR_F) -> Result<f32> {
        unsafe {
            let units: Vec<u16> = s.encode_utf16().collect();
            let layout = |size: f32| -> Result<(IDWriteTextFormat, f32)> {
                let f = self.write.CreateTextFormat(w!("Segoe UI"), None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, &HSTRING::from(crate::i18n::code()))?;
                f.SetTextAlignment(if middle { DWRITE_TEXT_ALIGNMENT_CENTER } else { DWRITE_TEXT_ALIGNMENT_LEADING })?;
                f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                let mut m = DWRITE_TEXT_METRICS::default();
                self.write.CreateTextLayout(&units, &f, 10_000.0, 100.0)?.GetMetrics(&mut m)?;
                Ok((f, m.widthIncludingTrailingWhitespace.ceil()))
            };
            let room = r.right - r.left;
            let (mut f, mut wide) = layout(size)?;
            if wide > room {
                (f, wide) = layout((size * room / wide * 0.99).max(8.0))?;
            }
            self.text(s, &f, r, c)?;
            Ok(wide)
        }
    }

    unsafe fn stroke(&self, points: &[(f32, f32)], width: f32, c: D2D1_COLOR_F) -> Result<()> {
        unsafe {
            let b = self.target.CreateSolidColorBrush(&c, None)?;
            for p in points.windows(2) {
                let at = |p: (f32, f32)| windows_numerics::Vector2 { X: p.0, Y: p.1 };
                self.target.DrawLine(at(p[0]), at(p[1]), &b, width, None);
            }
            Ok(())
        }
    }

    /// The name of a button, in its round mark.
    unsafe fn pill(&self, name: &str, x: f32, middle: f32, on: bool, dim: f32) -> Result<f32> {
        unsafe {
            let name = glyph::name(name);
            let wide = if name.chars().count() > 1 { 36.0 } else { 28.0 };
            let r = rect(x, middle - 14.0, wide, 28.0);
            let ink = if on { rgba(DARK, 1.0) } else { rgba(INK, dim) };
            self.fill(r, 14.0, if on { rgba(DARK, 0.16) } else { rgba(0xffffff, 0.12 * dim) })?;
            match glyph::lines(name, x + wide / 2.0, middle, 6.0) {
                Some(lines) => crate::overlay::joined(&self.target, &lines, 1.8, ink)?,
                None => self.text(name, &self.small, r, ink)?,
            }
            Ok(wide)
        }
    }

    /// A key in the bottom row: the button that presses it, and what it does.
    unsafe fn button(&self, name: &str, what: &str, r: D2D_RECT_F, on: bool, dim: f32) -> Result<()> {
        unsafe {
            let name = glyph::name(name);
            self.fill(r, 14.0, if on { rgba(AMBER, dim) } else { rgba(0xffffff, 0.06 * dim) })?;
            let wide = if name.chars().count() > 1 { 36.0 } else { 28.0 };
            let room = r.right - r.left - 24.0 - wide - 9.0;
            let ink = if on { rgba(DARK, 1.0) } else { rgba(INK, dim) };
            // Measured by drawing it out of sight, so the two can sit in the middle together.
            let long = self.line(what, rect(0.0, -200.0, room, 20.0), 16.0, DWRITE_FONT_WEIGHT_NORMAL, false, ink)?.min(room);
            let left = (r.left + r.right - wide - 9.0 - long) / 2.0;
            let middle = (r.top + r.bottom) / 2.0;
            self.pill(name, left, middle, on, dim)?;
            self.line(what, rect(left + wide + 9.0, r.top, long + 1.0, r.bottom - r.top), 16.0, DWRITE_FONT_WEIGHT_NORMAL, false, ink)?;
            Ok(())
        }
    }

    /// A microphone, around this point.
    unsafe fn mic(&self, x: f32, y: f32, c: D2D1_COLOR_F) -> Result<()> {
        unsafe {
            self.fill(rect(x - 4.0, y - 11.0, 8.0, 14.0), 4.0, c)?;
            let cup: Vec<_> = (0..=12).map(|i| (i as f32 / 12.0 * std::f32::consts::PI).sin_cos()).map(|(s, c)| (x - c * 7.5, y - 1.0 + s * 7.5)).collect();
            self.stroke(&cup, 1.8, c)?;
            self.stroke(&[(x, y + 6.5), (x, y + 11.0)], 1.8, c)?;
            self.stroke(&[(x - 4.5, y + 11.0), (x + 4.5, y + 11.0)], 1.8, c)
        }
    }

    /// Above the keys: the microphone, the words offered, and what R3 and B do.
    unsafe fn strip(&self, s: &State, shown: &Shown, dim: f32) -> Result<()> {
        unsafe {
            let middle = STRIP + STRIP_H / 2.0;
            if s.hearing != Hearing::Off {
                let what = if s.hearing == Hearing::Listening { t("Listening") } else { t("Writing it down") };
                self.line(what, rect(PAD, STRIP, WIDTH - PAD * 2.0, STRIP_H), 22.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, true, rgba(AMBER, 1.0))?;
                return Ok(());
            }
            let quiet = rgba(0xa9a9b0, dim);
            let mut left = PAD;
            if s.mic {
                let faint = if s.secret { 0.35 * dim } else { dim };
                self.pill("L3", left + 8.0, middle, false, faint)?;
                self.mic(left + 66.0, middle, rgba(INK, faint))?;
                left += 96.0 + 12.0;
            }
            // Moving and closing, at the other end.
            let right = WIDTH - PAD - 176.0;
            self.pill("R3", right + 8.0, middle, false, dim)?;
            let (x, y) = (right + 64.0, middle);
            self.stroke(&[(x - 9.0, y), (x + 9.0, y)], 1.8, quiet)?;
            self.stroke(&[(x, y - 9.0), (x, y + 9.0)], 1.8, quiet)?;
            for (a, b) in [(1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
                let tip = (x + a * 10.0, y + b * 10.0);
                let back = |side: f32| (tip.0 - a * 3.5 + b * side, tip.1 - b * 3.5 + a * side);
                self.stroke(&[back(3.5), tip, back(-3.5)], 1.8, quiet)?;
            }
            self.pill("B", right + 104.0, middle, false, dim)?;
            let (x, y) = (right + 152.0, middle);
            self.stroke(&[(x - 6.0, y - 6.0), (x + 6.0, y + 6.0)], 1.8, quiet)?;
            self.stroke(&[(x - 6.0, y + 6.0), (x + 6.0, y - 6.0)], 1.8, quiet)?;

            let room = right - 12.0 - left;
            if s.secret {
                let (x, y) = (left + 14.0, middle);
                self.fill(rect(x - 7.0, y - 2.0, 14.0, 11.0), 2.5, quiet)?;
                self.stroke(&[(x - 4.5, y - 1.0), (x - 4.5, y - 6.0), (x - 2.5, y - 9.0), (x + 2.5, y - 9.0), (x + 4.5, y - 6.0), (x + 4.5, y - 1.0)], 1.8, quiet)?;
                self.line(t("Password: no suggestions, and nothing is kept"), rect(left + 34.0, STRIP, room - 34.0, STRIP_H), 16.0, DWRITE_FONT_WEIGHT_NORMAL, false, quiet)?;
                return Ok(());
            }
            if shown.offers.is_empty() {
                return Ok(());
            }
            self.pill("\u{2191}", left, middle, false, dim)?;
            let left = left + 28.0 + 12.0;
            let cell = (right - 12.0 - left - 12.0 * 2.0) / suggest::SHOWN as f32;
            for (i, word) in shown.offers.iter().enumerate() {
                let r = rect(left + i as f32 * (cell + 12.0), STRIP, cell, STRIP_H);
                let chosen = s.pick == Some(i);
                if chosen {
                    self.fill(r, 14.0, rgba(AMBER, 1.0))?;
                }
                let ink = if chosen { rgba(DARK, 1.0) } else { rgba(INK, if i == 0 { dim } else { 0.75 * dim }) };
                self.line(word, rect(r.left + 10.0, STRIP, cell - 20.0, STRIP_H), 22.0, DWRITE_FONT_WEIGHT_NORMAL, true, ink)?;
            }
            Ok(())
        }
    }

    /// In place of the keys, while it listens.
    unsafe fn hearing(&self, s: &State, shown: &Shown) -> Result<()> {
        unsafe {
            let all = rect(PAD, KEYS, WIDTH - PAD * 2.0, 3.0 * (KEY_H + GAP) - GAP);
            self.fill(all, 18.0, rgba(0xffffff, 0.05))?;
            let step = (all.right - all.left - 120.0) / BARS as f32;
            let middle = all.top + 88.0;
            for (i, loud) in shown.heard.iter().enumerate() {
                let high = 6.0 + loud * 104.0;
                let c = rgba(AMBER, if s.hearing == Hearing::Listening { 1.0 } else { 0.4 });
                self.fill(rect(all.left + 60.0 + i as f32 * step, middle - high / 2.0, step * 0.55, high), step * 0.275, c)?;
            }
            let what = if s.hearing == Hearing::Listening { t("Speak normally. The text goes in when you stop.") } else { "" };
            self.line(what, rect(all.left + 24.0, all.bottom - 54.0, all.right - all.left - 48.0, 34.0), 18.0, DWRITE_FONT_WEIGHT_NORMAL, true, rgba(0xa9a9b0, 1.0))?;
            Ok(())
        }
    }

    /// Below the keys: what the other buttons do, each a key of its own.
    unsafe fn foot(&self, s: &State) -> Result<()> {
        unsafe {
            // A width of 0 takes what the others leave.
            let row = |keys: &[(&str, &str, f32, bool, f32)]| -> Result<()> {
                let fixed: f32 = keys.iter().map(|k| k.2).sum();
                let rest = keys.iter().filter(|k| k.2 == 0.0).count().max(1) as f32;
                let free = (WIDTH - PAD * 2.0 - fixed - GAP * (keys.len() - 1) as f32) / rest;
                let mut left = PAD;
                for &(name, what, wide, on, dim) in keys {
                    let wide = if wide == 0.0 { free } else { wide };
                    self.button(name, what, rect(left, FOOT, wide, FOOT_H), on, dim)?;
                    left += wide + GAP;
                }
                Ok(())
            };
            if s.hearing != Hearing::Off {
                let listening = s.hearing == Hearing::Listening;
                return row(&[("A", t("Done"), 0.0, listening, if listening { 1.0 } else { 0.35 }), ("B", t("Cancel"), 334.0, false, 1.0)]);
            }
            if s.adjust {
                return row(&[("LS", t("Move"), 250.0, false, 1.0), ("RS", t("Size"), 250.0, false, 1.0), ("A", t("Done"), 0.0, true, 1.0)]);
            }
            let caps = if s.shift == Shift::Lock { t("Caps") } else { t("Shift") };
            let space = if s.pick.is_some() { t("Use word") } else { t("Space") };
            row(&[
                ("Y", caps, 132.0, s.shift != Shift::Off, 1.0),
                ("LB", t("Accents"), 140.0, s.layer == Layer::Accents, 1.0),
                ("A", space, 0.0, s.pick.is_some(), 1.0),
                ("RB", "123", 112.0, s.layer == Layer::Symbols, 1.0),
                ("X", t("Delete"), 132.0, false, 1.0),
                ("\u{2630}", t("Enter"), 132.0, false, 1.0),
            ])
        }
    }

    unsafe fn draw(&mut self, s: &State, shown: &Shown) -> Result<()> {
        unsafe {
            let all = RECT { left: 0, top: 0, right: self.size.cx, bottom: self.size.cy };
            self.target.BindDC(self.dc, &all)?;
            self.target.BeginDraw();
            self.target.Clear(None);
            let panel = rect(0.5, 0.5, self.size.cx as f32 / self.scale - 1.0, self.size.cy as f32 / self.scale - 1.0);
            self.fill(panel, 26.0, rgba(0x111113, 1.0))?;
            if s.adjust {
                self.outline(rect(1.5, 1.5, panel.right - 2.5, panel.bottom - 2.5), 25.0, rgba(AMBER, 1.0))?;
            } else {
                self.outline(panel, 26.0, rgba(0xffffff, 0.12))?;
            }
            // While it is being moved, the keys step back behind what to do.
            let dim = if s.adjust { 0.12 } else { 1.0 };
            self.strip(s, shown, dim)?;
            if s.hearing == Hearing::Off {
                self.keys(s, dim)?;
            } else {
                self.hearing(s, shown)?;
            }
            if s.adjust {
                let middle = rect(PAD, KEYS, WIDTH - PAD * 2.0, 3.0 * (KEY_H + GAP) - GAP);
                self.text(t("Left stick moves it. Right stick up or down changes its size."), &self.message, middle, rgba(INK, 1.0))?;
            }
            self.foot(s)?;
            self.target.EndDraw(None, None)?;
            self.opacity = look().opacity;
            self.present()
        }
    }

    unsafe fn keys(&self, s: &State, dim: f32) -> Result<()> {
        unsafe {
            let key_w = (WIDTH - PAD * 2.0 - SPLIT - GAP * 8.0) / 10.0;
            let half = key_w * 5.0 + GAP * 4.0;
            for side in 0..2 {
                let left = PAD + side as f32 * (half + SPLIT);
                for row in 0..3 {
                    for col in 0..5 {
                        let r = rect(left + col as f32 * (key_w + GAP), KEYS + row as f32 * (KEY_H + GAP), key_w, KEY_H);
                        let here = s.at[side] == (col, row) && !s.adjust;
                        // While a word is being chosen, where the sticks point steps back.
                        let (bg, ink) = match (here && s.pick.is_none(), s.down[side]) {
                            (true, true) => (rgba(0xffffff, 1.0), rgba(DARK, 1.0)),
                            (true, false) => (rgba(AMBER, 1.0), rgba(DARK, 1.0)),
                            _ => (rgba(0xffffff, 0.06 * dim), rgba(INK, dim)),
                        };
                        self.fill(r, 14.0, bg)?;
                        self.text(&key(s.layer, s.shift != Shift::Off, side, (col, row)).to_string(), &self.key_font, r, ink)?;
                        if here && s.pick.is_some() {
                            self.outline(rect(r.left + 0.5, r.top + 0.5, key_w - 1.0, KEY_H - 1.0), 13.5, rgba(AMBER, 0.8))?;
                        } else if here {
                            let tag = rect(r.right - 32.0, r.top + 5.0, 26.0, 16.0);
                            self.line(glyph::name(["LT", "RT"][side]), tag, 12.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, true, rgba(DARK, 0.75))?;
                        }
                    }
                }
            }
            Ok(())
        }
    }
}

/// Drawn into a file, for `--overlay`.
pub fn picture(what: &str, path: &str) -> Result<()> {
    let mut s = State::new();
    let mut shown = Shown::default();
    let language = crate::i18n::code();
    let mut typed = suggest::Typing::default();
    let start = if language == "pt-BR" { "receita de bolo de cen" } else { "th" };
    start.chars().for_each(|c| {
        typed.typed(c);
    });
    s.mic = true;
    s.at = [(2, 0), (3, 1)];
    match what {
        "keyboard-word" => s.pick = Some(1),
        "keyboard-empty" => s.mic = false,
        "keyboard-password" => s.secret = true,
        "keyboard-moving" => s.adjust = true,
        "keyboard-shift" => (s.shift, s.layer) = (Shift::Lock, Layer::Accents),
        "keyboard-voice" => s.hearing = Hearing::Listening,
        "keyboard-writing" => s.hearing = Hearing::Writing,
        _ => {}
    }
    if !matches!(what, "keyboard-empty" | "keyboard-password") {
        shown.offers = typed.offers(language);
    }
    if what == "keyboard-voice" {
        shown.heard = std::array::from_fn(|i| ((i as f32 * 0.55).sin() * (i as f32 * 0.17).cos()).abs() * 0.9);
    }
    s.offers = shown.offers.len();
    unsafe {
        let mut v = View::new(KeyboardLook { place: None, size: 1.0, opacity: 100 })?;
        v.draw(&s, &shown)?;
        let _ = GdiFlush();
        let _ = crate::overlay::save(v.bits, v.size, path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_can_be_aimed_at() {
        for (name, round) in [("square", false), ("round", true)] {
            let mut hit = std::collections::HashSet::new();
            for i in -20..=20 {
                for j in -20..=20 {
                    let (x, y) = (i as f32 / 20.0, j as f32 / 20.0);
                    if !round || x.hypot(y) <= 1.0 {
                        hit.insert(aim((x, y), (2, 1)));
                    }
                }
            }
            assert_eq!(hit.len(), 15, "{name} stick");
        }
        assert_eq!(aim((0.0, 0.0), (0, 0)), (2, 1));
        assert_eq!(aim((-0.71, 0.71), (2, 1)), (0, 0));
        assert_eq!(aim((1.0, 0.0), (2, 1)), (4, 1));
    }

    #[test]
    fn every_layer_is_full() {
        for l in [Layer::Letters, Layer::Symbols, Layer::Accents] {
            assert!(rows(l).iter().all(|r| r.chars().count() == 10), "{l:?}");
        }
    }

    #[test]
    fn types_shifts_repeats_and_closes() {
        let (t, rest) = (Instant::now(), Pad::default());
        let button = |b: XINPUT_GAMEPAD_BUTTON_FLAGS| Pad { buttons: b.0, ..rest };
        // Opened with Y still held: that press is not a shift.
        let mut k = Keys::new(button(XINPUT_GAMEPAD_Y));
        assert!(k.step(button(XINPUT_GAMEPAD_Y), t).is_empty());
        k.step(rest, t);
        assert_eq!(k.state.shift, Shift::Off);

        k.step(button(XINPUT_GAMEPAD_Y), t);
        k.step(rest, t);
        let left = Pad { triggers: [true, false], sticks: [(-1.0, 0.0), (0.0, 0.0)], ..rest };
        assert_eq!(k.step(left, t), [Act::Type('A')]);
        assert!(k.step(left, t).is_empty());
        k.step(rest, t);
        assert_eq!(k.step(Pad { triggers: [false, true], ..rest }, t), [Act::Type('k')]);
        k.step(rest, t);

        let x = button(XINPUT_GAMEPAD_X);
        assert_eq!(k.step(x, t), [Act::Press(VK_BACK)]);
        assert!(k.step(x, t + Duration::from_millis(100)).is_empty());
        assert_eq!(k.step(x, t + Duration::from_millis(450)), [Act::Press(VK_BACK)]);
        k.step(rest, t);

        assert!(k.step(button(XINPUT_GAMEPAD_B), t).is_empty());
        assert_eq!(k.step(rest, t), [Act::Close]);
    }

    #[test]
    fn the_d_pad_chooses_a_word_when_there_is_one() {
        let (t, rest) = (Instant::now(), Pad::default());
        let mut k = Keys::new(rest);
        let tap = |k: &mut Keys, b: XINPUT_GAMEPAD_BUTTON_FLAGS| {
            let acts = k.step(Pad { buttons: b.0, ..rest }, t);
            // Held for longer, it does nothing more by itself here.
            k.step(rest, t);
            acts
        };
        // No words: it moves the text cursor, as before.
        assert_eq!(tap(&mut k, XINPUT_GAMEPAD_DPAD_UP), [Act::Press(VK_UP)]);
        k.state.offers = 3;
        assert!(tap(&mut k, XINPUT_GAMEPAD_DPAD_UP).is_empty());
        assert_eq!(k.state.pick, Some(0));
        tap(&mut k, XINPUT_GAMEPAD_DPAD_LEFT);
        assert_eq!(k.state.pick, Some(0));
        for _ in 0..4 {
            assert!(tap(&mut k, XINPUT_GAMEPAD_DPAD_RIGHT).is_empty());
        }
        assert_eq!(tap(&mut k, XINPUT_GAMEPAD_A), [Act::Use(2)]);
        assert_eq!(k.state.pick, None);
        // Back down to the keys, where A is the space again.
        tap(&mut k, XINPUT_GAMEPAD_DPAD_UP);
        assert!(tap(&mut k, XINPUT_GAMEPAD_DPAD_DOWN).is_empty());
        assert_eq!(tap(&mut k, XINPUT_GAMEPAD_A), [Act::Press(VK_SPACE)]);
        assert_eq!(tap(&mut k, XINPUT_GAMEPAD_DPAD_DOWN), [Act::Press(VK_DOWN)]);
        // The words went away while one was chosen.
        tap(&mut k, XINPUT_GAMEPAD_DPAD_UP);
        k.state.offers = 0;
        assert_eq!(tap(&mut k, XINPUT_GAMEPAD_A), [Act::Press(VK_SPACE)]);
        // Using a word with the button still down does not repeat a space.
        k.state.offers = 1;
        tap(&mut k, XINPUT_GAMEPAD_DPAD_UP);
        let a = Pad { buttons: XINPUT_GAMEPAD_A.0, ..rest };
        assert_eq!(k.step(a, t), [Act::Use(0)]);
        assert!(k.step(a, t + Duration::from_secs(2)).is_empty());
    }

    #[test]
    fn l3_listens_only_when_it_may() {
        let (t, rest) = (Instant::now(), Pad::default());
        let button = |b: XINPUT_GAMEPAD_BUTTON_FLAGS| Pad { buttons: b.0, ..rest };
        let l3 = button(XINPUT_GAMEPAD_LEFT_THUMB);
        let mut k = Keys::new(rest);
        assert!(k.step(l3, t).is_empty());
        k.step(rest, t);
        (k.state.mic, k.state.secret) = (true, true);
        assert!(k.step(l3, t).is_empty());
        k.step(rest, t);
        k.state.secret = false;
        assert_eq!(k.step(l3, t), [Act::Listen]);
        k.step(rest, t);
        // The triggers type nothing while it listens, and B cancels without closing.
        k.state.hearing = Hearing::Listening;
        assert!(k.step(Pad { triggers: [true, true], ..rest }, t).is_empty());
        k.step(rest, t);
        assert_eq!(k.step(button(XINPUT_GAMEPAD_A), t), [Act::Said]);
        k.state.hearing = Hearing::Writing;
        assert!(k.step(rest, t).is_empty());
        assert!(k.step(button(XINPUT_GAMEPAD_A), t).is_empty());
        k.step(button(XINPUT_GAMEPAD_B), t);
        assert_eq!(k.step(rest, t), [Act::Hush]);
    }

    #[test]
    fn r3_moves_and_resizes_until_done() {
        let (t, rest) = (Instant::now(), Pad::default());
        let button = |b: XINPUT_GAMEPAD_BUTTON_FLAGS| Pad { buttons: b.0, ..rest };
        let later = |ms| t + Duration::from_millis(ms);
        let mut k = Keys::new(rest);
        k.step(rest, t);
        assert!(k.step(button(XINPUT_GAMEPAD_RIGHT_THUMB), later(10)).is_empty());
        assert!(k.state.adjust);
        k.step(rest, later(20));

        // Left stick right and down; right stick up: bigger. Triggers type nothing.
        let push = Pad { triggers: [true, true], sticks: [(1.0, -1.0), (0.0, 1.0)], ..rest };
        let acts = k.step(push, later(40));
        let [Act::Adjust { dx, dy, grow }] = acts[..] else { panic!("{acts:?}") };
        assert!(dx > 20.0 && (dx - dy).abs() < 0.01 && grow > 1.0, "{dx} {dy} {grow}");
        // A resting stick moves nothing.
        assert!(k.step(Pad { sticks: [(0.1, 0.0), (0.0, -0.1)], ..rest }, later(60)).is_empty());

        // B ends it on release, without closing the keyboard.
        assert!(k.step(button(XINPUT_GAMEPAD_B), later(70)).is_empty());
        assert_eq!(k.step(rest, later(80)), [Act::Placed]);
        assert!(!k.state.adjust);
        k.step(button(XINPUT_GAMEPAD_RIGHT_THUMB), later(90));
        k.step(rest, later(100));
        assert_eq!(k.step(button(XINPUT_GAMEPAD_A), later(110)), [Act::Placed]);
    }

    #[test]
    fn only_what_was_held_before_opening_is_released() {
        let (right, ctrl) = (VK_RBUTTON.0 as usize, VK_LCONTROL.0 as usize);
        let mut g = Gate { held: [false; 256] };
        g.held[ctrl] = true;
        // Steam's right click: neither half gets through.
        assert!(!g.passes(right, false, true));
        assert!(!g.passes(right, true, true));
        // Ctrl was down when it opened: let go once, and blocked from then on.
        assert!(g.passes(ctrl, true, true));
        assert!(!g.passes(ctrl, false, true));
        assert!(!g.passes(ctrl, true, true));
        // A real mouse and keyboard always work.
        assert!(g.passes(right, false, false) && g.passes(right, true, false));
    }

    /// Sends real input, so it runs only when asked: `cargo test -- --ignored hooks`.
    /// Steam sends Ctrl, Alt and F5 for Y on the desktop, where that opens the keyboard.
    #[test]
    #[ignore = "sends input to the desktop"]
    fn hooks_stop_the_shortcuts_that_steam_sends() {
        let key = |vk: VIRTUAL_KEY, flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: flags, ..Default::default() } },
        };
        let (down, up) = (KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP);
        let press = [key(VK_LCONTROL, down), key(VK_LMENU, down), key(VK_F24, down), key(VK_F24, up), key(VK_LMENU, up), key(VK_LCONTROL, up)];
        let heard = || unsafe {
            assert_eq!(SendInput(&press, size_of::<INPUT>() as i32), press.len() as u32);
            std::thread::sleep(Duration::from_millis(200));
            let (mut m, mut n) = (MSG::default(), 0);
            while PeekMessageW(&mut m, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE).as_bool() {
                n += 1;
            }
            n
        };
        unsafe { RegisterHotKey(None, 1, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_F24.0.into()) }.unwrap();
        assert_eq!(heard(), 1);
        let hooks = Hooks::new().unwrap();
        assert_eq!(heard(), 0);
        drop(hooks);
        assert_eq!(heard(), 1);
        let _ = unsafe { UnregisterHotKey(None, 1) };
    }

    #[test]
    #[ignore = "sends input to the desktop"]
    fn hooks_stop_made_up_input() {
        static SEEN: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());
        // Hooked first, so Windows calls it last: it sees only what the keyboard lets through.
        unsafe extern "system" fn see_key(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
            unsafe {
                let k = &*(lp.0 as *const KBDLLHOOKSTRUCT);
                if k.flags.contains(LLKHF_INJECTED) {
                    SEEN.lock().unwrap().push((wp.0 as u32, k.vkCode));
                }
                CallNextHookEx(None, code, wp, lp)
            }
        }
        unsafe extern "system" fn see_mouse(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
            unsafe {
                let m = &*(lp.0 as *const MSLLHOOKSTRUCT);
                if m.flags & LLMHF_INJECTED != 0 {
                    SEEN.lock().unwrap().push((wp.0 as u32, 0));
                }
                CallNextHookEx(None, code, wp, lp)
            }
        }
        let key = |vk: VIRTUAL_KEY, flags, extra| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: flags, dwExtraInfo: extra, ..Default::default() } },
        };
        let mouse = |flags| INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: flags, ..Default::default() } } };
        let settle = |all: &[INPUT]| {
            assert_eq!(unsafe { SendInput(all, size_of::<INPUT>() as i32) }, all.len() as u32);
            let until = Instant::now() + Duration::from_millis(150);
            while Instant::now() < until {
                unsafe { MsgWaitForMultipleObjects(None, false, 10, QS_ALLINPUT) };
                pump();
            }
            std::mem::take(&mut *SEEN.lock().unwrap())
        };
        let (down, up) = (KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP);
        let f24 = u32::from(VK_F24.0);
        unsafe {
            let watch = [
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(see_key), None, 0).unwrap(),
                SetWindowsHookExW(WH_MOUSE_LL, Some(see_mouse), None, 0).unwrap(),
            ];
            assert_eq!(settle(&[key(VK_F24, down, 0)]), [(WM_KEYDOWN, f24)]);
            let hooks = Hooks::new().unwrap();
            // Down since before: its release passes.
            assert_eq!(settle(&[key(VK_F24, up, 0)]), [(WM_KEYUP, f24)]);
            assert_eq!(settle(&[key(VK_F24, down, 0), key(VK_F24, up, 0)]), []);
            assert_eq!(settle(&[mouse(MOUSEEVENTF_RIGHTDOWN), mouse(MOUSEEVENTF_RIGHTUP)]), []);
            assert_eq!(settle(&[mouse(MOUSEEVENTF_LEFTDOWN), mouse(MOUSEEVENTF_LEFTUP)]), []);
            // Our own keys still type.
            assert_eq!(settle(&[key(VK_F24, down, OURS), key(VK_F24, up, OURS)]), [(WM_KEYDOWN, f24), (WM_KEYUP, f24)]);
            drop(hooks);
            assert_eq!(settle(&[key(VK_F24, down, 0), key(VK_F24, up, 0)]).len(), 2);
            for h in watch {
                let _ = UnhookWindowsHookEx(h);
            }
        }
    }

    /// Types with a stand-in controller into a window of its own, and stops if another one comes to
    /// the front: `TV_MODE_TEST_PAD=<file> cargo test -- --ignored types_into`.
    #[test]
    #[ignore = "sends input to the desktop"]
    fn types_into_a_window_and_leaves_passwords_alone() {
        // A window that is typed into has to turn keys into letters.
        let rest = |ms: u64| {
            let (from, mut m) = (Instant::now(), MSG::default());
            while from.elapsed() < Duration::from_millis(ms) {
                unsafe {
                    MsgWaitForMultipleObjects(None, false, 5, QS_ALLINPUT);
                    while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&m);
                        DispatchMessageW(&m);
                    }
                }
            }
        };
        let path = std::env::var("TV_MODE_TEST_PAD").expect("TV_MODE_TEST_PAD names the stand-in controller");
        assert!(crate::i18n::force("pt-BR"));
        sys::init_com();
        crate::config::remove(suggest::WORDS);
        let edit = |parent: Option<HWND>, y: i32, style: WINDOW_STYLE, w: i32, h: i32| unsafe {
            CreateWindowExW(WS_EX_TOPMOST, if parent.is_some() { w!("EDIT") } else { w!("STATIC") }, w!("Keyboard test"), style | WS_VISIBLE, 60, y, w, h, parent, None, None, None).unwrap()
        };
        let window = edit(None, 60, WS_POPUP | WS_CAPTION, 640, 200);
        let plain = edit(Some(window), 10, WS_CHILD | WS_BORDER, 500, 40);
        let secret = edit(Some(window), 60, WS_CHILD | WS_BORDER | WINDOW_STYLE(ES_PASSWORD as u32), 500, 40);
        let text = |h: HWND| unsafe {
            let mut b = [0u16; 200];
            let n = SendMessageW(h, WM_GETTEXT, Some(WPARAM(200)), Some(LPARAM(b.as_mut_ptr() as isize))).0;
            String::from_utf16_lossy(&b[..n as usize])
        };
        let focus = |h: HWND| unsafe {
            let _ = SetWindowTextW(h, w!(""));
            sys::may_take_the_front();
            let _ = SetForegroundWindow(window);
            let _ = SetFocus(Some(h));
            rest(600);
        };
        let pad = |buttons: u16, side: Option<usize>, stick: (f32, f32), pull: bool| {
            assert!(unsafe { GetForegroundWindow() } == window, "another window is in front");
            let v = |s: usize| if side == Some(s) { stick } else { (0.0, 0.0) };
            let t = |s: usize| if side == Some(s) && pull { 1 } else { 0 };
            let new = format!("{path}.new");
            std::fs::write(&new, format!("{buttons} {} {} {} {} {} {}", t(0), t(1), v(0).0, v(0).1, v(1).0, v(1).1)).unwrap();
            std::fs::rename(new, &path).unwrap();
            rest(70);
        };
        let tap = |b: XINPUT_GAMEPAD_BUTTON_FLAGS| {
            pad(b.0, None, (0.0, 0.0), false);
            pad(0, None, (0.0, 0.0), false);
        };
        let write = |word: &str| {
            for c in word.chars() {
                let (side, at) = (0..30).map(|i| (i / 15, (i % 5, i % 15 / 5))).find(|(s, at)| key(Layer::Letters, false, *s, *at) == c).unwrap();
                let grid = || (-10..=10).flat_map(|x| (-10..=10).map(move |y| (x as f32 / 10.0, y as f32 / 10.0)));
                let stick = grid().find(|s| (0..15).all(|w| aim(*s, (w % 5, w / 5)) == at)).unwrap();
                pad(0, Some(side), stick, false);
                pad(0, Some(side), stick, true);
                pad(0, None, (0.0, 0.0), false);
            }
        };

        std::fs::write(&path, "0 0 0 0 0 0 0").unwrap();
        focus(plain);
        assert!(unsafe { GetForegroundWindow() } == window, "the test window could not come to the front");
        CLOSE.store(false, SeqCst);
        let keyboard = std::thread::spawn(|| {
            sys::init_com();
            unsafe { run(Pad::default()) }.map_err(|e| e.to_string())
        });
        rest(900);
        write("voce");
        assert_eq!(text(plain), "voce");
        tap(XINPUT_GAMEPAD_DPAD_UP);
        tap(XINPUT_GAMEPAD_A);
        assert_eq!(text(plain), "voc\u{ea} ");
        write(".");
        assert_eq!(text(plain), "voc\u{ea}.");
        tap(XINPUT_GAMEPAD_A);
        write("cen");
        tap(XINPUT_GAMEPAD_X);
        assert_eq!(text(plain), "voc\u{ea}. ce");

        focus(secret);
        write("senha");
        tap(XINPUT_GAMEPAD_LEFT_THUMB);
        rest(300);
        // With no words offered, this only moves the text cursor.
        tap(XINPUT_GAMEPAD_DPAD_UP);
        tap(XINPUT_GAMEPAD_A);
        let typed = text(secret);
        tap(XINPUT_GAMEPAD_B);
        let ended = Instant::now();
        while !keyboard.is_finished() && ended.elapsed() < Duration::from_secs(5) {
            rest(20);
        }
        CLOSE.store(true, SeqCst);
        keyboard.join().unwrap().unwrap();
        let kept = crate::config::load::<serde_json::Value>(suggest::WORDS).unwrap().to_string();
        println!("{typed:?} {kept}");
        assert!(typed.len() == 6 && typed.contains(' '), "{typed:?}");
        assert!(kept.contains("voc\u{ea}") && !kept.contains("senha"), "{kept}");
        crate::config::remove(suggest::WORDS);
        let _ = unsafe { DestroyWindow(window) };
    }

    #[test]
    fn two_controllers_read_as_one() {
        assert_eq!(combine(&[]), None);
        let a = Pad { buttons: XBOX, sticks: [(0.1, 0.0), (0.0, 0.0)], ..Default::default() };
        let b = Pad { buttons: XINPUT_GAMEPAD_A.0, triggers: [true, false], sticks: [(0.0, -0.9), (0.0, 0.0)] };
        let both = combine(&[a, b]).unwrap();
        assert_eq!(both.buttons, XBOX | XINPUT_GAMEPAD_A.0);
        assert_eq!(both.triggers, [true, false]);
        assert_eq!(both.sticks[0], (0.0, -0.9));
    }

    #[test]
    fn a_new_place_is_used_the_next_time_it_opens() {
        set_look(KeyboardLook { opacity: 70, size: 1.0, place: None });
        remember(KeyboardLook { opacity: 100, size: 1.3, place: Some((0.4, 0.2)) });
        assert_eq!(look(), KeyboardLook { opacity: 70, size: 1.3, place: Some((0.4, 0.2)) });
        assert_eq!(take_moved(), Some(look()));
        assert_eq!(take_moved(), None);
    }
}
