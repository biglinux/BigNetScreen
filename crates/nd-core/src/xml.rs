//! Text placed in XML or HTML markup, and read back.

#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

use std::borrow::Cow;

/// Escapes text for an XML or HTML attribute value or element body.
/// Characters XML 1.0 forbids are dropped: one in a device name or file name
/// would make a renderer refuse the whole document.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}') => {}
            _ => out.push(c),
        }
    }
    out
}

/// Text read out of XML or HTML markup, its predefined entities and character
/// references decoded once; what is neither stays as it is.
pub fn unescape(text: &str) -> Cow<'_, str> {
    if !text.contains('&') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, reference)) = rest.split_once('&') {
        out.push_str(before);
        // Searched up to the next `&` only, or text full of them would cost its
        // length squared.
        let named = reference.find(['&', ';']).and_then(|end| {
            let (name, after) = reference.split_at(end);
            Some((after.strip_prefix(';')?, character(name)?))
        });
        if let Some((after, character)) = named {
            out.push(character);
            rest = after;
        } else {
            out.push('&');
            rest = reference;
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// The character an entity or reference names, without its `&` and `;`.
fn character(name: &str) -> Option<char> {
    let code = match name {
        "amp" => return Some('&'),
        "lt" => return Some('<'),
        "gt" => return Some('>'),
        "quot" => return Some('"'),
        "apos" => return Some('\''),
        _ => name.strip_prefix('#')?,
    };
    let (digits, radix) = match code.strip_prefix('x') {
        Some(digits) => (digits, 16),
        None => (code, 10),
    };
    // `from_str_radix` takes a sign, which a reference may not have.
    if digits.starts_with('+') {
        return None;
    }
    char::from_u32(u32::from_str_radix(digits, radix).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// XML 1.0, 4.1 and 4.6.
    #[test]
    fn references_are_decoded_once() {
        for (text, read) in [
            ("Maria&apos;s TV &amp; Sound", "Maria's TV & Sound"),
            ("&#77;&#x61;ria", "Maria"),
            ("&#00000000000065;", "A"),
            ("&amp;lt;", "&lt;"),
            ("R&B; &#xD800; &", "R&B; &#xD800; &"),
            ("&#+65; &#x+41; é&é;", "&#+65; &#x+41; é&é;"),
        ] {
            assert_eq!(unescape(text), read);
        }
        let markup = "<a href=\"x\">&'";
        assert_eq!(unescape(&escape(markup)), markup);
    }

    /// A device on the network sends this text.
    #[test]
    fn ampersands_cost_their_length() {
        let text = "&".repeat(512 * 1024);
        // The fastest of three: a busy computer slows any one of them.
        let took = std::iter::repeat_with(|| {
            let started = std::time::Instant::now();
            assert_eq!(unescape(&text), text);
            started.elapsed()
        })
        .take(3)
        .min()
        .unwrap();
        assert!(took < std::time::Duration::from_secs(2), "took {took:?}");
    }

    #[test]
    fn device_metadata_is_escaped() {
        assert_eq!(
            escape(r#"<a href="x">&'"#),
            "&lt;a href=&quot;x&quot;&gt;&amp;&apos;"
        );
    }

    #[test]
    fn xml_illegal_characters_dropped() {
        assert_eq!(escape("a\u{1}b\tc\u{ffff}"), "ab\tc");
    }
}
