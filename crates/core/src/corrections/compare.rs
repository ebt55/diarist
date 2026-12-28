//! Comparing word lists: an edited line with the one on screen, and what the
//! model says with what it said before.

/// Above this many pairs of words [`common`] compares the middle of two lists
/// only (their common end is taken as it is), and above [`MANY_PAIRS`] only
/// their common start and end. No line comes near it, but joined ones could.
const SOME_PAIRS: usize = 4_000_000;
const MANY_PAIRS: usize = 64_000_000;

/// The words two lists share, as pairs of numbers: as many as possible; of
/// those, the ways with the fewest changed stretches; of those, the one that
/// takes the earlier word of `a`, then of `b`.
pub(super) fn common<A, B>(a: &[A], b: &[B]) -> Vec<(usize, usize)>
where
    A: PartialEq<B>,
{
    // A common start belongs to one of the best ways, and to the one asked
    // for. A common end does not have to: another way can be as good.
    let start = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (rest_a, rest_b) = (&a[start..], &b[start..]);
    let mut end = 0;
    if rest_a.len().saturating_mul(rest_b.len()) > SOME_PAIRS {
        let pairs = rest_a.iter().rev().zip(rest_b.iter().rev());
        end = pairs.take_while(|(x, y)| x == y).count();
    }
    let (mid_a, mid_b) = (&rest_a[..rest_a.len() - end], &rest_b[..rest_b.len() - end]);
    let mut out: Vec<(usize, usize)> = (0..start).map(|i| (i, i)).collect();
    if mid_a.len().saturating_mul(mid_b.len()) <= MANY_PAIRS {
        let pairs = longest(mid_a, mid_b).into_iter();
        out.extend(pairs.map(|(i, j)| (start + i, start + j)));
    }
    out.extend((0..end).map(|i| (a.len() - end + i, b.len() - end + i)));
    out
}

/// [`common`] by comparing every word with every other.
fn longest<A, B>(a: &[A], b: &[B]) -> Vec<(usize, usize)>
where
    A: PartialEq<B>,
{
    let (n, m) = (a.len(), b.len());
    if n == 0 || m == 0 {
        return Vec::new();
    }
    // The best from words i, j on: shared words, less a little for every
    // stretch that starts. Outside a stretch ([0]) and inside one ([1]).
    const SHARED: i64 = 1 << 32;
    const TAKE: u8 = 0;
    const SKIP_A: u8 = 1;
    const SKIP_B: u8 = 2;
    let mut below = vec![[0i64; 2]; m + 1];
    // The first best step from i, j: two bits for each of the two cases.
    let mut steps = vec![0u8; (n + 1) * (m + 1)];
    for i in (0..=n).rev() {
        let mut row = vec![[0i64; 2]; m + 1];
        for j in (0..=m).rev() {
            if (i, j) == (n, m) {
                continue;
            }
            let take = (i < n && j < m && a[i] == b[j]).then(|| below[j + 1][0] + SHARED);
            let skip_a = (i < n).then(|| below[j][1]);
            let skip_b = (j < m).then(|| row[j + 1][1]);
            let first_best = |new_stretch: i64| {
                let mut best = (i64::MIN, TAKE);
                for (value, step) in [
                    (take, TAKE),
                    (skip_a.map(|v| v - new_stretch), SKIP_A),
                    (skip_b.map(|v| v - new_stretch), SKIP_B),
                ] {
                    if let Some(v) = value.filter(|v| *v > best.0) {
                        best = (v, step);
                    }
                }
                best
            };
            let (outside, inside) = (first_best(1), first_best(0));
            row[j] = [outside.0, inside.0];
            steps[i * (m + 1) + j] = outside.1 | inside.1 << 2;
        }
        below = row;
    }
    let (mut out, mut i, mut j, mut inside) = (Vec::new(), 0, 0, 0);
    while (i, j) != (n, m) {
        match (steps[i * (m + 1) + j] >> (2 * inside)) & 3 {
            TAKE => {
                out.push((i, j));
                (i, j, inside) = (i + 1, j + 1, 0);
            }
            SKIP_A => (i, inside) = (i + 1, 1),
            _ => (j, inside) = (j + 1, 1),
        }
    }
    out
}

/// The stretches where two lists differ, as ranges of both, from the pairs
/// they share.
pub(super) fn between(
    shared: &[(usize, usize)],
    a: usize,
    b: usize,
) -> impl Iterator<Item = (std::ops::Range<usize>, std::ops::Range<usize>)> + '_ {
    let ends = shared.iter().copied().chain(std::iter::once((a, b)));
    ends.scan((0, 0), |from, (x, y)| {
        let gap = (from.0..x, from.1..y);
        *from = (x + 1, y + 1);
        Some(gap)
    })
}

/// Equal words in equal order. A collapsed loop is the same reading: where
/// one side has a word three or more times in a row, the other may have it
/// any number of times.
pub(super) fn same_reading<A: AsRef<str>, B: AsRef<str>>(a: &[A], b: &[B]) -> bool {
    fn times<T: AsRef<str>>(words: &[T]) -> usize {
        let word = words[0].as_ref();
        words.iter().take_while(|w| w.as_ref() == word).count()
    }
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].as_ref() != b[j].as_ref() {
            return false;
        }
        let (m, n) = (times(&a[i..]), times(&b[j..]));
        if m != n && m.max(n) < 3 {
            return false;
        }
        (i, j) = (i + m, j + n);
    }
    i == a.len() && j == b.len()
}

/// Whether `part` is `whole` with words left out.
pub(super) fn part_of(part: &[String], whole: &[String]) -> bool {
    let mut whole = whole.iter();
    part.iter().all(|w| whole.any(|x| x == w))
}

// ---- the edited line ---------------------------------------------------

/// A word of a typed line and what stands before it (`None`: one space).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub text: String,
    pub sep: Option<String>,
}

/// Cuts a typed line into words. `shown` is the line on screen.
///
/// Words are what stands between blanks. Where the old line has words without
/// a blank between them, whole old words are first taken off the front and
/// the back of a changed piece: one changed character in a sentence without
/// blanks must not replace the sentence.
pub fn tokens(text: &str, shown: &[Token]) -> Vec<Token> {
    let pieces = pieces(text);
    // The old line, cut the same way.
    let mut old: Vec<Vec<&str>> = Vec::new();
    for w in shown {
        match old.last_mut() {
            Some(piece) if w.sep.as_deref() == Some("") => piece.push(w.text.as_str()),
            _ => old.push(vec![w.text.as_str()]),
        }
    }
    let joined: Vec<String> = old.iter().map(|p| p.concat()).collect();
    let typed: Vec<&str> = pieces.iter().map(|p| p.0).collect();
    let shared = common(&joined, &typed);

    let mut out = Vec::new();
    for (a, b) in between(&shared, old.len(), pieces.len()) {
        for n in b.clone() {
            let (mut piece, sep) = (pieces[n].0, pieces[n].1.clone());
            let (mut front, mut back) = (Vec::new(), Vec::new());
            if n == b.start && !a.is_empty() && old[a.start].len() > 1 {
                for &w in &old[a.start] {
                    match piece.strip_prefix(w) {
                        Some(rest) if !rest.is_empty() => {
                            front.push(w);
                            piece = rest;
                        }
                        _ => break,
                    }
                }
            }
            if n + 1 == b.end && !a.is_empty() && old[a.end - 1].len() > 1 {
                // A piece that changed alone has given its front already.
                let given = if a.len() == 1 { front.len() } else { 0 };
                for &w in old[a.end - 1].iter().skip(given).rev() {
                    match piece.strip_suffix(w) {
                        Some(rest) if !rest.is_empty() => {
                            back.push(w);
                            piece = rest;
                        }
                        _ => break,
                    }
                }
            }
            let words = front
                .into_iter()
                .chain([piece])
                .chain(back.into_iter().rev());
            push_piece(&mut out, words, sep);
        }
        if b.end < pieces.len() {
            push_piece(
                &mut out,
                old[a.end].iter().copied(),
                pieces[b.end].1.clone(),
            );
        }
    }
    out
}

/// What stands between blanks, each with the blanks before it.
fn pieces(text: &str) -> Vec<(&str, Option<String>)> {
    let (mut out, mut rest) = (Vec::new(), text);
    loop {
        let word = rest.trim_start();
        if word.is_empty() {
            return out;
        }
        let blanks = &rest[..rest.len() - word.len()];
        let end = word.find(char::is_whitespace).unwrap_or(word.len());
        let sep = (!matches!(blanks, "" | " ")).then(|| blanks.to_owned());
        out.push((&word[..end], sep));
        rest = &word[end..];
    }
}

/// Words with nothing between them, and `sep` before the first.
fn push_piece<'t>(out: &mut Vec<Token>, words: impl Iterator<Item = &'t str>, sep: Option<String>) {
    for (n, w) in words.enumerate() {
        out.push(Token {
            text: w.to_owned(),
            sep: if n == 0 {
                sep.clone()
            } else {
                Some(String::new())
            },
        });
    }
}

/// A word that comes in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewWord {
    pub text: String,
    pub sep: Option<String>,
    /// The word of the line it is, by number; `None`: it was typed.
    pub keeps: Option<usize>,
}

/// The words `from..to` of the line on screen go, `new` comes in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stretch {
    pub from: usize,
    pub to: usize,
    pub new: Vec<NewWord>,
}

/// The changed stretches, first to last. A kept word whose separator changed
/// is part of one: it goes and comes back by its number. The first word of a
/// line shows no separator, so none is compared there.
pub fn stretches(shown: &[Token], new: &[Token]) -> Vec<Stretch> {
    let text = |t: &Token| t.text.clone();
    let old_text: Vec<String> = shown.iter().map(text).collect();
    let new_text: Vec<String> = new.iter().map(text).collect();
    let shared = common(&old_text, &new_text);
    let mut out: Vec<Stretch> = Vec::new();
    for (a, b) in between(&shared, shown.len(), new.len()) {
        if !a.is_empty() || !b.is_empty() {
            let typed = |t: &Token| NewWord {
                text: t.text.clone(),
                sep: t.sep.clone(),
                keeps: None,
            };
            out.push(Stretch {
                from: a.start,
                to: a.end,
                new: new[b.clone()].iter().map(typed).collect(),
            });
        }
        let (i, j) = (a.end, b.end);
        if i < shown.len() && j > 0 && shown[i].sep != new[j].sep {
            if out.last().is_none_or(|s| s.to != i) {
                out.push(Stretch {
                    from: i,
                    to: i,
                    new: Vec::new(),
                });
            }
            if let Some(s) = out.last_mut() {
                s.to = i + 1;
                s.new.push(NewWord {
                    text: new[j].text.clone(),
                    sep: new[j].sep.clone(),
                    keeps: Some(i),
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<&str> {
        s.split_whitespace().collect()
    }

    #[test]
    fn as_many_words_as_possible_then_the_fewest_stretches() {
        let c = |a: &str, b: &str| common(&words(a), &words(b));
        assert_eq!(c("a b c", "a x c"), [(0, 0), (2, 2)]);
        // One stretch, not two: the first `not` came in beside the second.
        assert_eq!(
            c("should stop not have", "should not not have"),
            [(0, 0), (2, 2), (3, 3)]
        );
        assert_eq!(c("a", "b a c a"), [(0, 3)]);
        // Of equal ways the earlier word, so a common end is not always taken.
        assert_eq!(c("p c x", "q c x d x"), [(1, 1), (2, 2)]);
        assert_eq!(c("", "a"), []);
        assert_eq!(c("a b", "c d"), []);
        assert_eq!(c("a b", "a b"), [(0, 0), (1, 1)]);
    }

    #[test]
    fn long_lists_keep_their_common_start_and_end() {
        let a: Vec<u32> = (0..9_000).collect();
        let mut b = a.clone();
        b.splice(10..20, [100_000]);
        let pairs = common(&a, &b);
        assert_eq!(pairs.len(), 8_990);
        assert_eq!(pairs[10], (20, 11));
        // Nothing in the middle is compared any more: it is one stretch.
        let c: Vec<u32> = (0..9_000)
            .map(|n| if n == 0 || n == 8_999 { n } else { n + 1 })
            .collect();
        assert_eq!(common(&a, &c), [(0, 0), (8_999, 8_999)]);
    }

    #[test]
    fn a_collapsed_loop_is_the_same_reading() {
        let same = |a: &str, b: &str| same_reading(&words(a), &words(b));
        assert!(same("so the the the cat", "so the cat"));
        assert!(same("so the cat", "so the the the the cat"));
        assert!(!same("yes yes", "yes"));
        assert!(same("yes yes", "yes yes"));
        assert!(!same("so the", "so the cat"));
        assert!(same("", ""));
    }

    #[test]
    fn a_line_is_cut_at_blanks_which_are_kept_when_they_are_unusual() {
        let t = |text: &str, sep: Option<&str>| Token {
            text: text.into(),
            sep: sep.map(str::to_owned),
        };
        assert_eq!(
            tokens("  we met\tnow ", &[]),
            [t("we", Some("  ")), t("met", None), t("now", Some("\t"))]
        );
        assert_eq!(tokens(" \n", &[t("we", None)]), []);
        // A word with a blank inside comes apart, and reads the same.
        assert_eq!(
            tokens(
                "in New\u{a0}York",
                &[t("in", None), t("New\u{a0}York", None)]
            ),
            [t("in", None), t("New", None), t("York", Some("\u{a0}"))]
        );
    }
}
