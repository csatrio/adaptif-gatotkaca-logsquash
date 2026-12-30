//! Word splitting (DESIGN.md 4.1). A splitter cuts text into words; concatenating the words
//! gives the original text back, so splitting is always lossless.

/// The longest default word, in characters. Longer alphanumeric runs are cut into chunks.
pub const MAX_WORD_CHARS: usize = 64;

/// Cuts text into words. Implementations must be lossless: the words of a string, concatenated
/// in order, are exactly that string.
pub trait Splitter: Send + Sync {
    /// Byte length of the first word of `rest`. `rest` is never empty; the result is at least 1
    /// and ends on a character boundary.
    fn word_len(&self, rest: &str) -> usize;

    /// Identifier stored in the folder manifest, so a folder is only opened with its own splitter.
    fn id(&self) -> u16;
}

/// Alphanumeric runs (up to 64 characters) are words; every other character is a word.
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultSplitter;

/// Like [`DefaultSplitter`], but a backslash plus the next character is one word, and `\u` plus four
/// hex digits is one word, so JSON escapes do not glue onto the following word.
#[derive(Debug, Clone, Copy, Default)]
pub struct JsonEscapeSplitter;

fn default_word_len(rest: &str) -> usize {
    let first = rest.chars().next().expect("rest is not empty");
    if !first.is_alphanumeric() {
        return first.len_utf8();
    }
    for (count, (index, ch)) in rest.char_indices().enumerate() {
        if !ch.is_alphanumeric() || count == MAX_WORD_CHARS {
            return index;
        }
    }
    rest.len()
}

impl Splitter for DefaultSplitter {
    fn word_len(&self, rest: &str) -> usize {
        default_word_len(rest)
    }

    fn id(&self) -> u16 {
        1
    }
}

impl Splitter for JsonEscapeSplitter {
    fn word_len(&self, rest: &str) -> usize {
        let Some(after) = rest.strip_prefix('\\') else {
            return default_word_len(rest);
        };
        match after.chars().next() {
            None => 1,
            Some('u') if after.len() >= 5 && after.as_bytes()[1..5].iter().all(u8::is_ascii_hexdigit) => 6,
            Some(c) => 1 + c.len_utf8(),
        }
    }

    fn id(&self) -> u16 {
        2
    }
}

/// The splitter of a column, chosen at run time: [`JsonEscapeSplitter`] for a column with `json_escapes()`, else
/// [`DefaultSplitter`]. A `match` in place of a trait object, so the calls stay static.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColumnSplitter {
    /// [`DefaultSplitter`].
    #[default]
    Default,
    /// [`JsonEscapeSplitter`].
    JsonEscape,
}

impl ColumnSplitter {
    /// `JsonEscape` if `json_escapes` is set, else `Default`.
    pub fn new(json_escapes: bool) -> Self {
        if json_escapes { Self::JsonEscape } else { Self::Default }
    }
}

impl Splitter for ColumnSplitter {
    fn word_len(&self, rest: &str) -> usize {
        match self {
            Self::Default => DefaultSplitter.word_len(rest),
            Self::JsonEscape => JsonEscapeSplitter.word_len(rest),
        }
    }

    fn id(&self) -> u16 {
        match self {
            Self::Default => DefaultSplitter.id(),
            Self::JsonEscape => JsonEscapeSplitter.id(),
        }
    }
}

/// Splits `text` into its words (used by tests and tools).
pub fn split_words<'a, S: Splitter>(splitter: &S, mut text: &'a str) -> Vec<&'a str> {
    let mut words = Vec::new();
    while !text.is_empty() {
        let n = splitter.word_len(text);
        let (word, rest) = text.split_at(n);
        words.push(word);
        text = rest;
    }
    words
}
