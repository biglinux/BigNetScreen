//! The environment variables that change one decision for one run, to diagnose
//! a receiver or a driver (`docs/configuration.md` lists them).
//!
//! A value nobody can read is logged and left out, so a typo never passes for
//! a measurement.

use std::ops::RangeInclusive;
use std::str::FromStr;

/// The number in `variable`, moved into `range`.
pub fn number<T>(variable: &str, range: RangeInclusive<T>) -> Option<T>
where
    T: FromStr + PartialOrd + Copy,
{
    read(variable, |value| number_in(value, &range))
}

/// Whether `variable` turns its switch on (`1`, `true`, `yes`, `on`) or off
/// (`0`, `false`, `no`, `off`).
pub fn switch(variable: &str) -> Option<bool> {
    read(variable, switch_from)
}

fn read<T>(variable: &str, parse: impl FnOnce(&str) -> Option<T>) -> Option<T> {
    let value = std::env::var_os(variable)?;
    let parsed = value.to_str().map(str::trim).and_then(parse);
    if parsed.is_none() {
        tracing::warn!(variable, ?value, "unreadable value; ignored");
    }
    parsed
}

fn number_in<T>(value: &str, range: &RangeInclusive<T>) -> Option<T>
where
    T: FromStr + PartialOrd + Copy,
{
    let number: T = value.parse().ok()?;
    if number < *range.start() {
        return Some(*range.start());
    }
    if number > *range.end() {
        return Some(*range.end());
    }
    // NaN passes both comparisons and is in no range.
    range.contains(&number).then_some(number)
}

fn switch_from(value: &str) -> Option<bool> {
    let is_one_of = |words: [&str; 4]| words.iter().any(|word| value.eq_ignore_ascii_case(word));
    if is_one_of(["1", "true", "yes", "on"]) {
        Some(true)
    } else if is_one_of(["0", "false", "no", "off"]) {
        Some(false)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_stay_in_range() {
        for (value, read) in [
            ("40", Some(40)),
            ("0", Some(5)),
            ("9999", Some(500)),
            ("-1", None),
            ("99999999999", None),
            ("4O", None),
            ("", None),
        ] {
            assert_eq!(number_in(value, &(5_u32..=500)), read, "{value:?}");
        }
        for (value, read) in [
            ("1.5", Some(1.5)),
            ("inf", Some(2.0)),
            ("-inf", Some(1.0)),
            ("NaN", None),
        ] {
            assert_eq!(number_in(value, &(1.0..=2.0)), read, "{value:?}");
        }
    }

    #[test]
    fn switches_take_both_words() {
        for value in ["1", "true", "Yes", "ON"] {
            assert_eq!(switch_from(value), Some(true), "{value:?}");
        }
        for value in ["0", "False", "no", "off"] {
            assert_eq!(switch_from(value), Some(false), "{value:?}");
        }
        for value in ["", "2", "enable"] {
            assert_eq!(switch_from(value), None, "{value:?}");
        }
    }

    #[test]
    fn unset_variables_change_nothing() {
        assert_eq!(number("BIGNETSCREEN_TEST_UNSET", 0_u32..=1), None);
        assert_eq!(switch("BIGNETSCREEN_TEST_UNSET"), None);
    }
}
