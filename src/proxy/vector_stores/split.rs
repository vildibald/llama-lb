//! Splitting a text into chunks that overlap.

/// No tokenizer is asked, as this is about right for all of them: English has about four letters for
/// a token, and languages with accents fewer.
const LETTERS: usize = 3;

/// What a character counts for. Chinese, Japanese and Korean ones are about a token each.
const fn weight(c: char) -> usize {
    if c as u32 >= 0x2e80 { LETTERS } else { 1 }
}

/// Splits a text into chunks of at most so many tokens, which begin with the end of the one before.
/// They end where a paragraph, a line, a sentence or at least a word does, if there is one in their
/// last quarter.
pub fn split(text: &str, tokens: u32, overlap: u32) -> Vec<&str> {
    let (most, overlap) = (tokens as usize * LETTERS, overlap as usize * LETTERS);
    let mut chunks = Vec::new();
    let mut start = 0;
    loop {
        let rest = &text[start..];
        let end = forward(rest, most);
        if end == rest.len() {
            chunks.push(rest.trim());
            break;
        }
        let from = forward(rest, most - most / 4);
        let end = start + from + best_end(&rest[from..end]);
        chunks.push(text[start..end].trim());
        start = next_start(text, start, end, overlap);
    }
    chunks.retain(|chunk| !chunk.is_empty());
    chunks
}

/// Where a chunk begins that repeats the end of the one before, at the beginning of a word.
fn next_start(text: &str, start: usize, end: usize, overlap: usize) -> usize {
    let mut left = overlap;
    let mut at = end;
    for (i, c) in text[start..end].char_indices().rev() {
        let Some(less) = left.checked_sub(weight(c)) else {
            break;
        };
        left = less;
        at = start + i;
    }
    let is_inside = !text[..at].ends_with(char::is_whitespace);
    if is_inside && let Some(space) = text[at..end].find(char::is_whitespace) {
        at += space;
    }
    // Each chunk has to be about something new.
    if at > start { at } else { end }
}

/// The place after so much text, or its end.
fn forward(text: &str, most: usize) -> usize {
    let mut sum = 0;
    for (i, c) in text.char_indices() {
        sum += weight(c);
        if sum > most {
            return i;
        }
    }
    text.len()
}

/// The best place in a text to end a chunk, or its end if there is none.
fn best_end(text: &str) -> usize {
    let after = |mark: &str| text.rfind(mark).map(|at| at + mark.len());
    after("\n\n")
        .or_else(|| after("\n"))
        .or_else(|| {
            let ends = [". ", "! ", "? ", "。"].into_iter();
            ends.filter_map(after).max()
        })
        .or_else(|| after(" "))
        .unwrap_or(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_texts_stay_whole() {
        assert_eq!(split(" Ahoj, svet. \n", 100, 50), ["Ahoj, svet."]);
        assert_eq!(split(" \n ", 100, 50), [""; 0]);
    }

    #[test]
    fn chunks_end_at_the_best_place_and_overlap() {
        let sentence = "Kĺzavá pracovná doba platí pre všetkých. ";
        let text = format!("{}\n\n{}", sentence.repeat(7), sentence.repeat(20));
        let chunks = split(&text, 100, 30);
        assert_eq!(chunks[0], sentence.repeat(7).trim());
        for pair in chunks.windows(2) {
            assert!(pair[0].chars().count() <= 300);
            assert!(pair[0].ends_with('.'), "{pair:?}");
            let words: Vec<_> = pair[1].split(' ').take(5).collect();
            assert!(pair[0].contains(&words.join(" ")), "{pair:?}");
        }
        assert!(text.trim_end().ends_with(chunks.last().unwrap()));
    }

    #[test]
    fn nothing_is_lost_without_an_overlap() {
        for text in [
            "slovo ".repeat(1000),
            "a".repeat(5000),
            "漢字。".repeat(900),
        ] {
            let chunks = split(&text, 100, 0);
            assert!(chunks.len() > 5);
            let bare = |text: &str| text.replace(' ', "");
            assert_eq!(bare(&chunks.concat()), bare(&text));
            let weigh = |chunk: &&str| chunk.chars().map(weight).sum::<usize>();
            assert!(chunks.iter().map(weigh).all(|weight| weight <= 300));
        }
    }

    #[test]
    fn any_overlap_comes_to_an_end() {
        let text = format!("{} {}", "a".repeat(2000), "b c ".repeat(500));
        for overlap in [0, 1, 49, 50] {
            assert!(split(&text, 100, overlap).len() < 100, "{overlap}");
        }
    }
}
