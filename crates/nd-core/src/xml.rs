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
        let decoded = reference
            .split_once(';')
            .and_then(|(name, after)| Some((character(&name[1..])?, after)));
        if let Some((character, after)) = decoded {
            out.push(character);
            rest = after;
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
        ] {
            assert_eq!(unescape(text), read);
        }
        let markup = "<a href=\"x\">&'";
        assert_eq!(unescape(&escape(markup)), markup);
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
