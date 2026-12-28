pub use crate::tool_info::titlecase;

/// Render a label on one line by joining Unicode-whitespace-separated words.
pub fn single_line(text: &str) -> String {
    if text.len() < 64 {
        return join_words(text);
    }
    let text = text.trim();
    let mut clean = 0;
    for chunk in text.as_bytes().chunks(256) {
        // Printable ASCII has no whitespace other than spaces. Include the previous byte
        // in the search so a doubled space straddling two chunks also stops the proof.
        let printable = chunk.iter().fold(true, |valid, &byte| valid & (b' '..=b'~').contains(&byte));
        let end = clean + chunk.len();
        if !printable || text[clean.saturating_sub(1)..end].contains("  ") {
            break;
        }
        clean = end;
    }
    if clean == text.len() {
        return text.to_owned();
    }

    if clean == 0 {
        return join_words(text);
    }

    // Keep the proven prefix. If it ends mid-word, do not add a separator at the join.
    let (prefix, rest) = text.split_at(clean);
    let space = !prefix.ends_with(' ') && rest.starts_with(char::is_whitespace);
    let mut line = join_words(rest);
    line.reserve_exact(prefix.len() + usize::from(space));
    if space {
        line.insert(0, ' ');
    }
    line.insert_str(0, prefix);
    line.into_boxed_str().into_string()
}

#[inline(never)]
fn join_words(text: &str) -> String {
    let mut words = text.split_whitespace();
    let Some(first) = words.next() else { return String::new() };
    let mut line = first.to_owned();
    for word in words {
        line.push(' ');
        line.push_str(word);
    }
    line
}

/// `Locale.duration`: `850ms`, `12.4s`, `3m 5s`, `2h 10m`, `1d 4h`.
pub fn duration(input: f64) -> String {
    if input < 1000.0 {
        let millis = input as u16;
        if f64::from(millis) == input {
            return whole_milliseconds(millis);
        }
        return format!("{}ms", opencode_api_types::js::number_to_string(input));
    }
    if input < 60_000.0 {
        let seconds = input / 1000.0;
        // An exact midpoint between tenths has denominator 20. In binary only the
        // quarter-second fractions have no factor of 5 left in that denominator.
        // JavaScript toFixed rounds those ties up, rather than to even.
        let adjusted = match seconds.fract() {
            0.25 | 0.75 => seconds + 0.05,
            _ => seconds,
        };
        return format!("{adjusted:.1}s");
    }
    let input = input.floor() as u64;
    if input < 3_600_000 {
        return format!("{}m {}s", input / 60_000, input % 60_000 / 1000);
    }
    if input < 86_400_000 {
        return format!("{}h {}m", input / 3_600_000, input % 3_600_000 / 60_000);
    }
    format!("{}d {}h", input / 86_400_000, input % 86_400_000 / 3_600_000)
}

/// Whole, nonnegative milliseconds below one second need just decimal digits.
fn whole_milliseconds(millis: u16) -> String {
    let mut text = *b"000ms";
    text[0] += (millis / 100) as u8;
    text[1] += (millis / 10 % 10) as u8;
    text[2] += (millis % 10) as u8;
    let start = if millis >= 100 {
        0
    } else if millis >= 10 {
        1
    } else {
        2
    };
    std::str::from_utf8(&text[start..]).expect("duration digits are ASCII").to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_matches_locale_duration() {
        assert_eq!(duration(850.0), "850ms");
        assert_eq!(duration(12_400.0), "12.4s");
        // `toFixed` rounds an exact tie up; 1.45 is just below its tie.
        assert_eq!(duration(1_250.0), "1.3s");
        assert_eq!(duration(2_250.0), "2.3s");
        assert_eq!(duration(1_450.0), "1.4s");
        assert_eq!(duration(1_350.0), "1.4s");
        assert_eq!(duration(185_000.0), "3m 5s");
        assert_eq!(duration(7_800_000.0), "2h 10m");
        assert_eq!(duration(100_800_000.0), "1d 4h");
    }
    #[test]
    fn seconds_round_quarter_ties_but_not_their_neighbours_up() {
        for (ms, below, at, above) in [
            (1_250.0_f64, "1.2s", "1.3s", "1.3s"),
            (1_750.0, "1.7s", "1.8s", "1.8s"),
            (24_250.0, "24.2s", "24.3s", "24.3s"),
            (59_750.0, "59.7s", "59.8s", "59.8s"),
        ] {
            assert_eq!(duration(ms - 0.000_000_1), below);
            assert_eq!(duration(ms), at);
            assert_eq!(duration(ms + 0.000_000_1), above);
        }
        assert_eq!(duration(59_999.9), "60.0s");
        assert_eq!(duration(60_000.0), "1m 0s");
    }

    #[test]
    fn whole_millisecond_labels_preserve_the_number_format() {
        for millis in 0..1000 {
            assert_eq!(duration(f64::from(millis)), format!("{millis}ms"));
        }
        assert_eq!(duration(-0.0), "0ms");
        for value in [f64::NEG_INFINITY, -1000.0, -1.0, -0.5, 0.0125, 9.5, 125.125, 999.99] {
            assert_eq!(duration(value), format!("{}ms", opencode_api_types::js::number_to_string(value)));
        }
        assert_eq!(duration(1000.0), "1.0s");
    }
}
