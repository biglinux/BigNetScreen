//! Text placed in XML or HTML markup, and read back.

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

/// The digits of the longest reference decoded, `&#x10FFFF;` or `&#1114111;`,
/// with leading zeros to spare.
const MAX_REFERENCE_BYTES: usize = 16;

/// Text read out of XML or HTML markup, its predefined entities and character
/// references decoded once; what is neither stays as it is.
pub fn unescape(text: &str) -> Cow<'_, str> {
    if !text.contains('&') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        let (before, reference) = rest.split_at(at);
        out.push_str(before);
        // Searched this far only, or text full of `&` would cost its length squared.
        let end = reference
            .bytes()
            .take(MAX_REFERENCE_BYTES)
            .position(|byte| byte == b';');
        if let Some((character, end)) =
            end.and_then(|end| Some((character(&reference[1..end])?, end)))
        {
            out.push(character);
            rest = &reference[end + 1..];
        } else {
            out.push('&');
            rest = &reference[1..];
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
            ("&amp;lt;", "&lt;"),
            ("R&B; &#xD800; &", "R&B; &#xD800; &"),
            ("&#+65; &#x+41; é&é;", "&#+65; &#x+41; é&é;"),
        ] {
            assert_eq!(unescape(text), read);
        }
        let markup = "<a href=\"x\">&'";
        assert_eq!(unescape(&escape(markup)), markup);
    }

    /// Guards: hostile input: a device on the network sends this text.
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
