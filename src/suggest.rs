//! The words offered above the controller keyboard. No model: a list of common words for each
//! language, and a count of the words typed on this keyboard and of which one follows which.
//!
//! What it learns stays in `words.json`, beside the program. A word with a digit in it is never
//! learned, and nothing is learned in a field that Windows says is for a password, or before
//! Windows has said what the field is.
use crate::config;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;

pub const WORDS: &str = "words.json";
/// How many are offered.
pub const SHOWN: usize = 3;
/// Past this, every count is halved, so what is no longer typed makes room.
const MOST: usize = 5000;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Learned {
    words: HashMap<String, u32>,
    /// "one two": how often `two` came after `one`.
    pairs: HashMap<String, u32>,
}

/// Read the first time it is needed.
static LEARNED: Mutex<Option<Learned>> = Mutex::new(None);

fn learned<T>(f: impl FnOnce(&mut Learned) -> T) -> T {
    let mut all = LEARNED.lock().unwrap_or_else(|e| e.into_inner());
    f(all.get_or_insert_with(|| config::load(WORDS).unwrap_or_default()))
}

/// Forgets every word learned.
pub fn forget() {
    learned(|l| *l = Learned::default());
    config::remove(WORDS);
}

impl Learned {
    /// Counts words that were typed one after the other.
    fn add(&mut self, sentence: &[String]) {
        for w in sentence {
            *self.words.entry(w.clone()).or_default() += 1;
        }
        for two in sentence.windows(2) {
            *self.pairs.entry(format!("{} {}", two[0], two[1])).or_default() += 1;
        }
        for all in [&mut self.words, &mut self.pairs] {
            while all.len() > MOST {
                all.retain(|_, n| {
                    *n /= 2;
                    *n > 0
                });
            }
        }
    }

    /// The best words for what is being typed. `part` is the start of a word, or empty after a space.
    fn offer(&self, common: &[&str], before: &str, part: &str) -> Vec<String> {
        let start = fold(part);
        let known: HashMap<&str, usize> = common.iter().enumerate().map(|(i, w)| (*w, i)).collect();
        let score = |w: &str| {
            let after = if before.is_empty() { 0 } else { self.pairs.get(&format!("{before} {w}")).copied().unwrap_or(0) };
            let mine = self.words.get(w).copied().unwrap_or(0);
            let usual = known.get(w).map_or(0.0, |i| 30.0 * (1.0 - *i as f32 / common.len() as f32));
            // Only its accents are missing.
            let same = if !part.is_empty() && fold(w) == start { 40.0 } else { 0.0 };
            after.min(20) as f32 * 100.0 + mine.min(50) as f32 * 10.0 + usual + same
        };
        // A word seen once may be a slip, or something nobody wants shown again.
        let mine = self.words.iter().filter(|(w, n)| **n > 1 && !known.contains_key(w.as_str())).map(|(w, _)| w.as_str());
        let mut all: Vec<(&str, f32)> = common
            .iter()
            .copied()
            .chain(mine)
            .filter(|w| fold(w).starts_with(&start) && w.to_lowercase() != part.to_lowercase())
            .filter(|w| !part.is_empty() || *w != before)
            .map(|w| (w, score(w)))
            .collect();
        all.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(b.0)));
        all.into_iter().take(SHOWN).map(|(w, _)| dressed(w, part)).collect()
    }
}

/// Without capitals or accents, so "voce" finds "você".
fn fold(w: &str) -> String {
    w.chars()
        .flat_map(char::to_lowercase)
        .filter(|c| *c != '\u{307}')
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ã' | 'ä' | 'å' | 'ą' => 'a',
            'é' | 'è' | 'ê' | 'ë' | 'ę' => 'e',
            'í' | 'ì' | 'î' | 'ï' | 'ı' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'ç' | 'ć' => 'c',
            'ñ' | 'ń' => 'n',
            'ł' => 'l',
            'ś' | 'ş' => 's',
            'ź' | 'ż' => 'z',
            'ğ' => 'g',
            'ё' => 'е',
            '’' => '\'',
            c => c,
        })
        .collect()
}

/// The word with the capitals of what was typed.
fn dressed(word: &str, part: &str) -> String {
    let mut typed = part.chars().filter(|c| c.is_alphabetic());
    let Some(first) = typed.next().filter(|c| c.is_uppercase()) else { return word.into() };
    let mut rest = typed.peekable();
    if rest.peek().is_some() && rest.all(char::is_uppercase) {
        return word.to_uppercase();
    }
    let _ = first;
    let mut letters = word.chars();
    letters.next().map_or_else(String::new, |c| c.to_uppercase().chain(letters).collect())
}

fn in_word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '\'' | '’' | '-' | '_' | '@')
}

/// Worth learning: letters only, and neither one letter nor a whole address.
fn learnable(w: &str) -> bool {
    let long = w.chars().count();
    (2..=24).contains(&long) && w.chars().all(|c| c.is_alphabetic() || matches!(c, '\'' | '’' | '-')) && w.chars().any(char::is_alphabetic)
}

/// What was typed into the field since it was entered, as far as this keyboard knows.
#[derive(Default)]
pub struct Typing {
    text: String,
    /// The last thing typed was an offered word, and the space after it.
    just_used: bool,
}

/// What to send to put an offered word in.
#[derive(Debug, PartialEq)]
pub struct Put {
    pub erase: usize,
    pub text: String,
}

impl Typing {
    fn part(&self) -> &str {
        let at = self.text.char_indices().rev().take_while(|(_, c)| in_word(*c)).last().map_or(self.text.len(), |(i, _)| i);
        &self.text[at..]
    }

    /// The word before the one being typed, in the same sentence.
    fn before(&self) -> String {
        let head = self.text[..self.text.len() - self.part().len()].trim_end_matches(' ');
        let at = head.char_indices().rev().take_while(|(_, c)| in_word(*c)).last().map_or(head.len(), |(i, _)| i);
        head[at..].to_lowercase()
    }

    pub fn offers(&self, language: &str) -> Vec<String> {
        let part = self.part();
        // An address, a number or a name with a symbol: nothing to add.
        if part.chars().any(|c| !c.is_alphabetic() && !matches!(c, '\'' | '’' | '-')) {
            return Vec::new();
        }
        learned(|l| l.offer(common(language), &self.before(), part))
    }

    /// A character that is about to be typed. True: the space after an offered word goes first, so
    /// "word ." does not happen.
    pub fn typed(&mut self, c: char) -> bool {
        let close = std::mem::take(&mut self.just_used) && matches!(c, '.' | ',' | '?' | '!' | ':' | ';' | ')');
        if close {
            self.text.pop();
        }
        self.text.push(c);
        close
    }

    pub fn erased(&mut self) {
        self.just_used = false;
        self.text.pop();
    }

    pub fn used(&mut self, word: &str) -> Put {
        let part = self.part().to_string();
        // Only the end of it, when the start is already there as it should be.
        let put = match word.strip_prefix(part.as_str()) {
            Some(end) => Put { erase: 0, text: format!("{end} ") },
            None => Put { erase: part.chars().count(), text: format!("{word} ") },
        };
        self.text.truncate(self.text.len() - part.len());
        self.text.push_str(word);
        self.text.push(' ');
        self.just_used = true;
        put
    }

    /// Something said rather than typed.
    pub fn said(&mut self, words: &str) {
        self.just_used = false;
        self.text.push_str(words);
    }

    /// Whether what comes next needs a space before it.
    pub fn needs_space(&self) -> bool {
        self.text.chars().next_back().is_some_and(|c| !c.is_whitespace())
    }

    /// Another field, or another place in this one: what was typed no longer says what comes next.
    /// `learn`: Windows has said that the field is not for a password.
    pub fn leave(&mut self, learn: bool) {
        self.just_used = false;
        let text = std::mem::take(&mut self.text);
        if !learn {
            return;
        }
        let sentences = sentences(&text);
        if sentences.is_empty() {
            return;
        }
        learned(|l| {
            sentences.iter().for_each(|s| l.add(s));
            let _ = config::save(WORDS, l);
        });
    }
}

/// The words worth learning, in runs that were typed one after the other.
fn sentences(text: &str) -> Vec<Vec<String>> {
    let mut all = Vec::new();
    for part in text.split(['.', ',', '?', '!', ':', ';', '\n', '(', ')', '/', '"']) {
        for run in part.split(' ').filter(|w| !w.is_empty()).collect::<Vec<_>>().split(|w| !learnable(w)) {
            if !run.is_empty() {
                all.push(run.iter().map(|w| w.to_lowercase()).collect());
            }
        }
    }
    all
}

/// Common words, the most common first. Japanese, Korean and Chinese are not typed letter by
/// letter, so they have none.
fn common(language: &str) -> &'static [&'static str] {
    use std::sync::LazyLock;
    macro_rules! lists {
        ($($code:literal),*) => {
            static LISTS: LazyLock<Vec<(&str, Vec<&str>)>> =
                LazyLock::new(|| vec![$(($code, include_str!(concat!("../words/", $code, ".txt")).split_whitespace().collect())),*]);
        };
    }
    lists!("en", "pt-BR", "es", "fr", "de", "it", "pl", "tr", "ru");
    LISTS.iter().find(|l| l.0 == language).map_or(&[], |l| l.1.as_slice())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    #[test]
    fn a_word_is_found_by_its_start() {
        let l = Learned::default();
        let list = ["que", "cenoura", "centro", "cena", "você", "vocês"];
        assert_eq!(l.offer(&list, "", "cen"), ["cenoura", "centro", "cena"]);
        // Without its accent, the same word comes first.
        assert_eq!(l.offer(&list, "", "voce"), ["você", "vocês"]);
        assert_eq!(l.offer(&list, "", "Cen")[0], "Cenoura");
        assert_eq!(l.offer(&list, "", "CEN")[0], "CENOURA");
        assert!(l.offer(&list, "", "cenoura").is_empty());
        assert!(l.offer(&list, "", "xyz").is_empty());
    }

    #[test]
    fn what_is_typed_often_comes_first() {
        let mut l = Learned::default();
        let list = ["centro", "cenoura", "de", "bolo"];
        l.add(&words("bolo de cenoura"));
        assert_eq!(l.offer(&list, "", "cen")[0], "cenoura");
        // After "de", the word that followed it before.
        assert_eq!(l.offer(&list, "de", "")[0], "cenoura");
        // A word that is in no list has to be typed twice.
        l.add(&words("silksong"));
        assert!(l.offer(&list, "", "sil").is_empty());
        l.add(&words("silksong"));
        assert_eq!(l.offer(&list, "", "sil"), ["silksong"]);
    }

    #[test]
    fn it_does_not_grow_for_ever() {
        let mut l = Learned::default();
        l.add(&words("fica fica fica fica"));
        for i in 0..MOST + 10 {
            l.add(&[format!("w{i}")]);
        }
        assert!(l.words.len() <= MOST && l.words.contains_key("fica"));
    }

    #[test]
    fn using_a_word_types_only_what_is_missing() {
        let mut t = Typing::default();
        "bolo de cen".chars().for_each(|c| assert!(!t.typed(c)));
        assert_eq!((t.part(), t.before().as_str()), ("cen", "de"));
        assert_eq!(t.used("cenoura"), Put { erase: 0, text: "oura ".into() });
        assert_eq!((t.part(), t.before().as_str()), ("", "cenoura"));
        // The full stop takes the place of the space.
        assert!(t.typed('.'));
        assert_eq!(t.text, "bolo de cenoura.");
        assert_eq!(t.before(), "");

        let mut t = Typing::default();
        "voce".chars().for_each(|c| { t.typed(c); });
        assert_eq!(t.used("você"), Put { erase: 4, text: "você ".into() });
        assert!(t.typed(',') && !t.typed(','));
    }

    #[test]
    fn numbers_and_addresses_are_not_learned() {
        assert_eq!(sentences("Oi, vou chegar tarde. a abc123 bolo joao@x"), [words("oi"), words("vou chegar tarde"), words("bolo")]);
        assert!(sentences("4111 1111 hunter2").is_empty());
        let mut t = Typing::default();
        "joao@ex".chars().for_each(|c| { t.typed(c); });
        assert!(t.offers("pt-BR").is_empty());
    }

    #[test]
    fn every_list_is_clean() {
        for code in ["en", "pt-BR", "es", "fr", "de", "it", "pl", "tr", "ru"] {
            let all = common(code);
            assert!(all.len() > 150, "{code} has {}", all.len());
            let mut seen = std::collections::HashSet::new();
            for w in all {
                assert!(seen.insert(w), "{code} has {w} twice");
                assert!(w.chars().all(|c| c.is_alphabetic() || c == '\'' || c == '-'), "{code}: {w}");
            }
        }
        assert!(common("ja").is_empty());
    }
}
