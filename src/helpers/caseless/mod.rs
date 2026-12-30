// Copied from caseless 0.2.2, Copyright (c) 2017 Simon Sapin, MIT.
// Modified: see VENDORED.md in this folder.

//! Unicode default case folding: what `frame/` compares words and text with. The part of the `caseless` crate in use.

mod case_folding_data;
use case_folding_data::CASE_FOLDING_TABLE;

/// `s` with full case folding, as the Unicode standard defines default caseless matching.
pub(crate) fn default_case_fold_str(s: &str) -> String {
    CaseFold { chars: s.chars(), queue: ['\0', '\0'] }.collect()
}

struct CaseFold<I> {
    chars: I,
    queue: [char; 2],
}

impl<I> Iterator for CaseFold<I>
where
    I: Iterator<Item = char>,
{
    type Item = char;

    fn next(&mut self) -> Option<char> {
        let c = self.queue[0];
        if c != '\0' {
            self.queue[0] = self.queue[1];
            self.queue[1] = '\0';
            return Some(c);
        }
        self.chars.next().map(
            |c| match CASE_FOLDING_TABLE.binary_search_by(|&(x, _)| x.cmp(&c)) {
                Err(_) => c,
                Ok(i) => {
                    let folded = CASE_FOLDING_TABLE[i].1;
                    self.queue = [folded[1], folded[2]];
                    folded[0]
                }
            },
        )
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let queue_len = if self.queue[0] == '\0' {
            0
        } else if self.queue[1] == '\0' {
            1
        } else {
            2
        };
        let (low, high) = self.chars.size_hint();
        (
            low.saturating_add(queue_len),
            high.and_then(|h| h.checked_mul(3))
                .and_then(|h| h.checked_add(queue_len)),
        )
    }
}
