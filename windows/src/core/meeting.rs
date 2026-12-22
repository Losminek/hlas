//! Offline extractive notes. Keep the original transcript intact, work on
//! borrowed sentence slices and bound the cost of very long imports.
use regex::Regex;
use std::sync::LazyLock;

static TASK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(úkol|ukol|todo|to do|action item|musím|musíme|připravím|připraví|pošlu|pošli|zajistím|ověřím|prosím o|nezapomeň|i will|i['’]ll|we will|we['’]ll|we need to|please send|please prepare|follow up)\b"
).unwrap()
});
static DECISION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(dohodli|domluvili|rozhodli|schválili|schváleno|platí že|vybrali|potvrdili|approved|we agreed|we decided|decision is|confirmed|we chose)\b"
).unwrap()
});
static NEGATIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(nemusím|nemusíme|neplatí|zrušeno|zrušili|odmítli|not|no need to|don['’]t|cancelled|rejected)\b"
).unwrap()
});

/// Abbreviations that usually continue the sentence. "p" is matched in
/// lowercase only, and "tis" often ends a sentence, so it needs a clear hint.
fn continues_after_abbreviation(token: &str, rest: &str) -> bool {
    let Some(next) = rest.chars().next() else {
        return false;
    };
    let is = |word: &str| token.chars().flat_map(char::to_lowercase).eq(word.chars());
    if is("tis") {
        return next.is_lowercase()
            || next.is_ascii_digit()
            || ["Kč", "CZK", "EUR", "USD"]
                .iter()
                .any(|c| rest.starts_with(c));
    }
    token == "p"
        || ["např", "ing", "mgr", "bc", "dr", "prof", "tj", "tzn", "tzv"]
            .into_iter()
            .any(is)
}

pub fn markdown(transcript: &str) -> String {
    let mut highlights = Vec::new();
    let mut decisions = Vec::new();
    let mut tasks = Vec::new();
    let mut start = 0;
    for (i, ch) in transcript.char_indices().chain([(transcript.len(), '\n')]) {
        if !matches!(ch, '.' | '?' | '!' | '\n') {
            continue;
        }
        let end = (i + ch.len_utf8()).min(transcript.len());
        // Preserve e-mail addresses, decimals and dates.
        if ch != '\n' && transcript[end..].starts_with(|c: char| !c.is_whitespace()) {
            continue;
        }
        if ch == '.' {
            let before = &transcript[..i];
            let next = transcript[end..].trim_start().chars().next();
            let token = before
                .rsplit(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or_default();
            if before.ends_with(|c: char| c.is_ascii_digit())
                && (next.is_some_and(|c| c.is_ascii_digit())
                    || (token.len() <= 2
                        && token.bytes().all(|c| c.is_ascii_digit())
                        && next.is_some_and(char::is_lowercase)))
            {
                continue;
            }
            if continues_after_abbreviation(token, transcript[end..].trim_start()) {
                continue;
            }
        }
        let line = transcript[start..end].trim();
        start = end;
        if line.is_empty() || line.len() > 900 {
            continue;
        }
        let positive = !line.ends_with('?') && !NEGATIVE.is_match(line);
        let mut matched = false;
        for (rule, list) in [(&*TASK, &mut tasks), (&*DECISION, &mut decisions)] {
            if positive && rule.is_match(line) {
                if list.len() < 40 && !list.contains(&line) {
                    list.push(line);
                }
                matched = true;
            }
        }
        if !matched && highlights.len() < 5 && !highlights.contains(&line) {
            highlights.push(line);
        }
        if tasks.len() == 40 && decisions.len() == 40 && highlights.len() == 5 {
            break;
        }
    }
    let mut out = String::with_capacity(transcript.len() + 512);
    out.push_str(
        "# Meeting Notes\n\nLocal excerpts. Review decisions and suggested tasks before sharing.\n",
    );
    for (heading, marker, rows) in [
        ("Highlights", "- ", highlights),
        ("Decisions", "- ", decisions),
        ("Tasks", "- [ ] ", tasks),
    ] {
        if rows.is_empty() {
            continue;
        }
        out.push_str("\n## ");
        out.push_str(heading);
        out.push_str("\n\n");
        for row in rows {
            out.push_str(marker);
            out.push_str(row);
            out.push('\n');
        }
    }
    out.push_str("\n## Transcript\n\n");
    out.push_str(transcript);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_transcript_with_czech_and_english() {
        let input = "Rozpočet je 1.5 milionu. Dohodli jsme se na 1. 2. 2027. Pošlu návrh. Pošlu návrh.\nWe approved version B. Please send it to jane@example.com.";
        let text = markdown(input);
        assert!(text.ends_with(input));
        assert!(text.contains("- Dohodli jsme se na 1. 2. 2027."));
        assert!(text.contains("- We approved version B."));
        assert_eq!(text.matches("- [ ] Pošlu návrh.").count(), 1);
        assert!(text.contains("- [ ] Please send it to jane@example.com."));
    }
    #[test]
    fn no_promises_from_negatives_or_questions() {
        let text =
            markdown("We did not agree. Not approved. Musíme něco koupit? Zrušeno, pošlu jindy.");
        assert!(!text.contains("## Tasks"));
        assert!(!text.contains("## Decisions"));
    }
    #[test]
    fn keeps_czech_ordinals_and_abbreviations_in_sentences() {
        for (input, heading, marker) in [
            ("Pošlu to do 15. prosince.", "Tasks", "- [ ] "),
            (
                "Připravím nabídku do 20. ledna pro pana Nováka.",
                "Tasks",
                "- [ ] ",
            ),
            ("Dohodli jsme se na pátku 18. prosince.", "Decisions", "- "),
            (
                "Rozhodli jsme se spustit provoz 1. února.",
                "Decisions",
                "- ",
            ),
            (
                "Zajistím materiál, např. kabely a patch panel.",
                "Tasks",
                "- [ ] ",
            ),
            ("Ověřím cenu u p. Nováka.", "Tasks", "- [ ] "),
            ("Schválili jsme 50 tis. Kč na školení.", "Decisions", "- "),
            ("Pošlu návrh Ing. Novákovi.", "Tasks", "- [ ] "),
            ("Zajistím NAPŘ. kabely.", "Tasks", "- [ ] "),
        ] {
            let expected = format!(
                "# Meeting Notes\n\nLocal excerpts. Review decisions and suggested tasks before sharing.\n\n## {heading}\n\n{marker}{input}\n\n## Transcript\n\n{input}"
            );
            assert_eq!(markdown(input), expected, "{input}");
        }
    }
    #[test]
    fn splits_real_sentence_boundaries() {
        for (input, highlight, task) in [
            (
                "Rozpočet je 15. Pošlu nabídku.",
                "Rozpočet je 15.",
                "Pošlu nabídku.",
            ),
            (
                "Koupíme switch. pošlu objednávku.",
                "Koupíme switch.",
                "pošlu objednávku.",
            ),
            (
                "Zavřeli jsme shop. Pošlu report.",
                "Zavřeli jsme shop.",
                "Pošlu report.",
            ),
            (
                "Koupíme kabely atd. Pošlu objednávku.",
                "Koupíme kabely atd.",
                "Pošlu objednávku.",
            ),
            (
                "Schválená částka je 50 tis. Pošlu objednávku.",
                "Schválená částka je 50 tis.",
                "Pošlu objednávku.",
            ),
            (
                "Máme hotový doc. Pošlu ho klientovi.",
                "Máme hotový doc.",
                "Pošlu ho klientovi.",
            ),
            (
                "Faktura je na 1500. pošlu ji zítra.",
                "Faktura je na 1500.",
                "pošlu ji zítra.",
            ),
            (
                "Zbývá varianta P. Pošlu ji zítra.",
                "Zbývá varianta P.",
                "Pošlu ji zítra.",
            ),
            (
                "Použijeme IPv6. pošlu report.",
                "Použijeme IPv6.",
                "pošlu report.",
            ),
        ] {
            let expected = format!(
                "# Meeting Notes\n\nLocal excerpts. Review decisions and suggested tasks before sharing.\n\n## Highlights\n\n- {highlight}\n\n## Tasks\n\n- [ ] {task}\n\n## Transcript\n\n{input}"
            );
            assert_eq!(markdown(input), expected, "{input}");
        }
    }
    #[test]
    fn keeps_abbreviation_at_end_of_transcript() {
        for input in ["Pošlu návrh Ing.", "Pošlu návrh Ing.   "] {
            let expected = format!(
                "# Meeting Notes\n\nLocal excerpts. Review decisions and suggested tasks before sharing.\n\n## Tasks\n\n- [ ] Pošlu návrh Ing.\n\n## Transcript\n\n{input}"
            );
            assert_eq!(markdown(input), expected, "{input}");
        }
    }
    #[test]
    fn bounded_summary_keeps_last_line() {
        let input = (0..10000)
            .map(|i| format!("I will review proposal {i}.\n"))
            .collect::<String>();
        let text = markdown(&input);
        assert_eq!(text.matches("- [ ] ").count(), 40);
        assert!(text.ends_with(&input));
    }
}
