//! Speaking in place of typing. The microphone is recorded until you stop talking, and whisper.cpp
//! writes it down on this PC. whisper.cpp and its model are downloaded the first time dictation is
//! turned on, checked against the sums below, and kept in `voice`, beside the program. It runs as a
//! program of its own, so a fault in it never takes Bigger Picture down.
use crate::config::Model;
use crate::i18n::{t, tf};
use crate::{sys, update};
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::CLSCTX_ALL;

struct Download {
    url: &'static str,
    sha256: &'static str,
    bytes: usize,
}

const ENGINE: Download = Download {
    url: "https://github.com/ggml-org/whisper.cpp/releases/download/v1.9.2/whisper-bin-x64.zip",
    sha256: "49dcc16de826f20bd53d44f947a1ae49dfa81f86cad67a64d80820cb192d674a",
    bytes: 8_200_000,
};
const LIGHT: Download = Download {
    url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-base-q5_1.bin",
    sha256: "422f1ae452ade6f30a004d7e5c6a43195e4433bc370bf23fac9cc591f01a8898",
    bytes: 59_700_000,
};
const PRECISE: Download = Download {
    url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-small-q5_1.bin",
    sha256: "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
    bytes: 190_100_000,
};

const PROGRAM: &str = "whisper-cli.exe";
const NO_WINDOW: u32 = 0x0800_0000;
/// Windows could not find a library the program needs.
const NO_LIBRARY: i32 = 0xC000_0135_u32 as i32;
const RATE: usize = 16_000;

/// Whether dictation can be used, for the settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Status {
    #[default]
    Missing,
    /// Percent downloaded.
    Getting(u8),
    Ready,
    Failed(String),
}

fn folder() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    exe.parent().map(PathBuf::from).unwrap_or_default().join("voice")
}

fn model_file(m: Model) -> PathBuf {
    folder().join(match m {
        Model::Light => "ggml-base-q5_1.bin",
        Model::Precise => "ggml-small-q5_1.bin",
    })
}

fn program() -> PathBuf {
    folder().join("engine").join(PROGRAM)
}

pub fn status(m: Model) -> Status {
    if program().exists() && model_file(m).exists() { Status::Ready } else { Status::Missing }
}

/// Downloads what is missing. `tell` hears how far it is.
pub fn get(m: Model, tell: impl Fn(Status)) {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, SeqCst) {
        return;
    }
    tell(Status::Getting(0));
    let r = fetch(m, &tell);
    BUSY.store(false, SeqCst);
    tell(match r {
        Ok(()) => status(m),
        Err(e) => Status::Failed(e),
    });
}

fn fetch(m: Model, tell: &impl Fn(Status)) -> Result<(), String> {
    let model = match m {
        Model::Light => LIGHT,
        Model::Precise => PRECISE,
    };
    let (no_engine, no_model) = (!program().exists(), !model_file(m).exists());
    let whole = if no_engine { ENGINE.bytes } else { 0 } + if no_model { model.bytes } else { 0 };
    let saving = |e: std::io::Error| tf("Could not save the download: {error}", &[("error", &e.to_string())]);
    let mut before = 0;
    let mut download = |d: &Download| {
        let mut said = 0;
        let data = update::get_telling(d.url, |got| {
            let percent = ((before + got) * 100 / whole.max(1)).min(99) as u8;
            if percent != said {
                said = percent;
                tell(Status::Getting(percent));
            }
        })
        .map_err(|e| tf("The download failed: {error}", &[("error", &e)]))?;
        before += d.bytes;
        if update::sha256(&data)? != d.sha256 {
            return Err(t("The download does not match its checksum, so it was not installed.").to_string());
        }
        Ok(data)
    };
    std::fs::create_dir_all(folder()).map_err(saving)?;
    if no_engine {
        let (zip, new) = (folder().join("engine.zip"), folder().join("engine.new"));
        std::fs::write(&zip, download(&ENGINE)?).map_err(saving)?;
        let _ = std::fs::remove_dir_all(&new);
        let r = update::unpack(&zip, &new);
        let _ = std::fs::remove_file(&zip);
        r?;
        // Only what the program needs, out of the folder the package has everything in.
        let here = folder().join("engine");
        let _ = std::fs::remove_dir_all(&here);
        std::fs::create_dir_all(&here).map_err(saving)?;
        for f in std::fs::read_dir(new.join("Release")).map_err(saving)?.flatten() {
            let name = f.file_name().to_string_lossy().to_string();
            if name == "whisper.dll" || name.starts_with("ggml") && name.ends_with(".dll") {
                std::fs::rename(f.path(), here.join(&name)).map_err(saving)?;
            }
        }
        // Last, because it being there means that all of it is.
        std::fs::rename(new.join("Release").join(PROGRAM), here.join(PROGRAM)).map_err(saving)?;
        let _ = std::fs::remove_dir_all(&new);
    }
    if no_model {
        let (to, new) = (model_file(m), model_file(m).with_extension("new"));
        std::fs::write(&new, download(&model)?).and_then(|_| std::fs::rename(&new, to)).map_err(saving)?;
    }
    Ok(())
}

/// One thing being said. Dropped, it stops listening and forgets it.
pub struct Dictation {
    answer: Receiver<Result<String, String>>,
    done: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    writing: Arc<AtomicBool>,
    loudness: Arc<AtomicU32>,
}

impl Dictation {
    pub fn start(m: Model, language: &'static str) -> Self {
        let (tx, answer) = channel();
        let d = Dictation { answer, done: Default::default(), cancelled: Default::default(), writing: Default::default(), loudness: Default::default() };
        let (done, cancelled, writing, loudness) = (d.done.clone(), d.cancelled.clone(), d.writing.clone(), d.loudness.clone());
        std::thread::spawn(move || {
            sys::init_com();
            let r = record(&done, &cancelled, &loudness).and_then(|sound| {
                writing.store(true, SeqCst);
                write_down(m, language, &sound, &cancelled)
            });
            let _ = tx.send(r);
        });
        d
    }

    /// Enough said: write it down.
    pub fn done(&self) {
        self.done.store(true, SeqCst);
    }

    pub fn is_writing(&self) -> bool {
        self.writing.load(SeqCst)
    }

    /// From 0 to 1.
    pub fn loudness(&self) -> f32 {
        f32::from_bits(self.loudness.load(SeqCst))
    }

    /// What was said, once it is written down. Empty: nothing was heard.
    pub fn answer(&self) -> Option<Result<String, String>> {
        match self.answer.try_recv() {
            Ok(r) => Some(r),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(t("The dictation stopped by itself.").into())),
        }
    }
}

impl Drop for Dictation {
    fn drop(&mut self) {
        self.cancelled.store(true, SeqCst);
    }
}

// ---------- Listening ----------

/// Tells talking from the sound of the room, a fiftieth of a second at a time.
struct Ear {
    /// How loud the room is by itself.
    room: f32,
    talked: u32,
    quiet: u32,
    heard: u32,
}

#[derive(Debug, PartialEq)]
enum Turn {
    Listen,
    Over,
    Nothing,
}

const PIECE: usize = RATE / 50;

impl Ear {
    fn new() -> Self {
        Ear { room: 0.008, talked: 0, quiet: 0, heard: 0 }
    }

    fn hear(&mut self, loud: f32) -> Turn {
        self.heard += 1;
        // Down at once, and up slowly, so a voice is not taken for the room.
        self.room = if loud < self.room { loud.max(0.0015) } else { (self.room * 1.002).min(0.05) };
        if loud > (self.room * 3.0).max(0.006) {
            self.talked += 1;
            self.quiet = 0;
        } else {
            self.quiet += 1;
        }
        let spoke = self.talked >= 10;
        if spoke && self.quiet >= 65 || self.heard >= 45 * 50 {
            Turn::Over
        } else if !spoke && self.heard >= 8 * 50 {
            Turn::Nothing
        } else {
            Turn::Listen
        }
    }
}

fn loudness(piece: &[i16]) -> f32 {
    let sum: f32 = piece.iter().map(|s| (f32::from(*s) / 32768.0).powi(2)).sum();
    (sum / piece.len().max(1) as f32).sqrt()
}

/// Records the microphone Windows is set to use. Empty: nothing was said.
fn record(done: &AtomicBool, cancelled: &AtomicBool, level: &AtomicU32) -> Result<Vec<i16>, String> {
    let failed = |e: windows::core::Error| {
        if e.code() == E_ACCESSDENIED {
            t("Windows does not let programs use the microphone. Allow it in Windows Settings, Privacy, Microphone.").to_string()
        } else {
            tf("The microphone could not be used: {error}", &[("error", e.message().trim())])
        }
    };
    unsafe {
        let mic = sys::devices().and_then(|d| d.GetDefaultAudioEndpoint(eCapture, eConsole)).map_err(|_| t("No microphone was found.").to_string())?;
        let client: IAudioClient = mic.Activate(CLSCTX_ALL, None).map_err(failed)?;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 1,
            nSamplesPerSec: RATE as u32,
            nAvgBytesPerSec: RATE as u32 * 2,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        // Windows turns whatever the microphone gives into what whisper takes.
        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 5_000_000, 0, &format, None).map_err(failed)?;
        let capture: IAudioCaptureClient = client.GetService().map_err(failed)?;
        client.Start().map_err(failed)?;
        let (mut sound, mut at, mut ear) = (Vec::<i16>::new(), 0, Ear::new());
        let started = Instant::now();
        let r = 'listen: loop {
            if cancelled.load(SeqCst) {
                break Ok(false);
            }
            if done.load(SeqCst) {
                break Ok(ear.talked >= 5);
            }
            // A microphone that gives nothing at all.
            if sound.is_empty() && started.elapsed() > Duration::from_secs(8) {
                break Ok(false);
            }
            std::thread::sleep(Duration::from_millis(15));
            loop {
                match capture.GetNextPacketSize() {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) => break 'listen Err(failed(e)),
                }
                let (mut data, mut frames, mut how) = (std::ptr::null_mut(), 0, 0);
                if let Err(e) = capture.GetBuffer(&mut data, &mut frames, &mut how, None, None) {
                    break 'listen Err(failed(e));
                }
                if how & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    sound.resize(sound.len() + frames as usize, 0);
                } else {
                    sound.extend_from_slice(std::slice::from_raw_parts(data as *const i16, frames as usize));
                }
                let _ = capture.ReleaseBuffer(frames);
            }
            while sound.len() >= at + PIECE {
                let loud = loudness(&sound[at..at + PIECE]);
                at += PIECE;
                level.store((loud * 9.0).sqrt().min(1.0).to_bits(), SeqCst);
                match ear.hear(loud) {
                    Turn::Listen => {}
                    Turn::Over => break 'listen Ok(ear.talked >= 10),
                    Turn::Nothing => break 'listen Ok(false),
                }
            }
        };
        let _ = client.Stop();
        r.map(|said| if said { sound } else { Vec::new() })
    }
}

// ---------- Writing it down ----------

fn wav(sound: &[i16]) -> Vec<u8> {
    let bytes = (sound.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + bytes).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&[1, 0, 1, 0]);
    out.extend_from_slice(&(RATE as u32).to_le_bytes());
    out.extend_from_slice(&(RATE as u32 * 2).to_le_bytes());
    out.extend_from_slice(&[2, 0, 16, 0]);
    out.extend_from_slice(b"data");
    out.extend_from_slice(&bytes.to_le_bytes());
    sound.iter().for_each(|s| out.extend_from_slice(&s.to_le_bytes()));
    out
}

fn write_down(m: Model, language: &str, sound: &[i16], cancelled: &AtomicBool) -> Result<String, String> {
    if sound.is_empty() {
        return Ok(String::new());
    }
    let failed = |e: std::io::Error| tf("The dictation did not work: {error}", &[("error", &e.to_string())]);
    let threads = (std::thread::available_parallelism().map_or(4, |n| n.get()) / 2).clamp(2, 8);
    // Told the wrong one, whisper translates instead of writing down.
    let language = language.split('-').next().unwrap_or("en");
    // Given straight to the program, so what was said is never in a file. `-of` with no kind of file
    // makes none: without it, reading from here leaves the words out of what it prints.
    let mut child = Command::new(program())
        .arg("-m")
        .arg(model_file(m))
        .args(["-l", language, "-t", &threads.to_string(), "-nt", "-np", "-sns", "-of", "none", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(NO_WINDOW)
        .spawn()
        .map_err(failed)?;
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    let sound = wav(sound);
    std::thread::spawn(move || stdin.map(|mut i| i.write_all(&sound)));
    let said = std::thread::spawn(move || {
        let mut all = Vec::new();
        stdout.map(|mut o| o.read_to_end(&mut all));
        all
    });
    let started = Instant::now();
    let end = loop {
        if let Some(end) = child.try_wait().map_err(failed)? {
            break end;
        }
        if cancelled.load(SeqCst) || started.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            let _ = child.wait();
            return if cancelled.load(SeqCst) { Ok(String::new()) } else { Err(t("Writing it down took too long. Try the fast voice model.").into()) };
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    if !end.success() {
        return Err(if end.code() == Some(NO_LIBRARY) {
            t("Dictation needs the Microsoft Visual C++ Redistributable (x64). Install it from microsoft.com and try again.").into()
        } else {
            tf("The dictation did not work: {error}", &[("error", &end.to_string())])
        });
    }
    Ok(tidy(&String::from_utf8_lossy(&said.join().unwrap_or_default())))
}

/// Leaves out what whisper says about sounds, such as "[Music]", and the full stop of a single
/// sentence, which a search does not want.
fn tidy(said: &str) -> String {
    let mut out = String::new();
    let mut until = None;
    for c in said.chars() {
        match (until, c) {
            (Some(end), c) if c == end => until = None,
            (Some(_), _) => {}
            (None, '[') => until = Some(']'),
            (None, '(') => until = Some(')'),
            (None, '*') => until = Some('*'),
            (None, '♪') => {}
            (None, c) => out.push(c),
        }
    }
    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    match out.strip_suffix(['.', '。']) {
        Some(one) if !one.contains(['.', '?', '!', '。', '？', '！']) => one.into(),
        _ if out.chars().all(|c| !c.is_alphanumeric()) => String::new(),
        _ => out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listen(ear: &mut Ear, loud: f32, pieces: usize) -> Turn {
        (0..pieces).map(|_| ear.hear(loud)).find(|t| *t != Turn::Listen).unwrap_or(Turn::Listen)
    }

    #[test]
    fn it_ends_after_you_stop_talking() {
        let mut e = Ear::new();
        assert_eq!(listen(&mut e, 0.002, 50), Turn::Listen);
        assert_eq!(listen(&mut e, 0.08, 60), Turn::Listen);
        // A breath between words.
        assert_eq!(listen(&mut e, 0.002, 40), Turn::Listen);
        assert_eq!(listen(&mut e, 0.08, 60), Turn::Listen);
        assert_eq!(listen(&mut e, 0.002, 70), Turn::Over);
    }

    #[test]
    fn a_quiet_room_and_a_click_are_nothing() {
        assert_eq!(listen(&mut Ear::new(), 0.002, 8 * 50), Turn::Nothing);
        let mut e = Ear::new();
        assert_eq!(listen(&mut e, 0.3, 3), Turn::Listen);
        assert_eq!(listen(&mut e, 0.002, 8 * 50), Turn::Nothing);
        // A noise that never ends does not listen for ever.
        assert_eq!(listen(&mut Ear::new(), 0.4, 46 * 50), Turn::Over);
    }

    #[test]
    fn only_the_words_are_kept() {
        assert_eq!(tidy(" Receita de bolo de cenoura.\n"), "Receita de bolo de cenoura");
        assert_eq!(tidy(" Oi. Tudo bem?\n Até logo."), "Oi. Tudo bem? Até logo.");
        assert_eq!(tidy("[Música] (risos) *suspiro* ♪"), "");
        assert_eq!(tidy(" ."), "");
        assert_eq!(tidy(" ..."), "");
    }

    /// `TV_MODE_TEST_SPEECH` names a 16 kHz wav, and `voice` has to be beside the test program.
    #[test]
    #[ignore = "needs the voice model"]
    fn speech_is_written_down() {
        let file = std::fs::read(std::env::var("TV_MODE_TEST_SPEECH").unwrap()).unwrap();
        let sound: Vec<i16> = file[44..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        for m in [Model::Light, Model::Precise] {
            let start = Instant::now();
            println!("{m:?}: {:?} in {:?}", write_down(m, "pt-BR", &sound, &AtomicBool::new(false)), start.elapsed());
        }
    }

    /// Downloads everything, about 260 MB, to beside the test program.
    #[test]
    #[ignore = "downloads the voice models"]
    fn the_downloads_arrive() {
        for m in [Model::Light, Model::Precise] {
            get(m, |s| if let Status::Failed(e) = s { panic!("{e}") });
            assert_eq!(status(m), Status::Ready);
        }
    }

    /// Opens the microphone for a moment, and keeps nothing.
    #[test]
    #[ignore = "uses the microphone"]
    fn the_microphone_opens() {
        sys::init_com();
        let done = Arc::new(AtomicBool::new(false));
        let later = done.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(600));
            later.store(true, SeqCst);
        });
        let level = AtomicU32::new(0);
        println!("{:?}", record(&done, &AtomicBool::new(false), &level).map(|s| s.len()));
    }
}
