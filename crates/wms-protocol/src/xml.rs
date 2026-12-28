//! XML text escaping shared by every hand-built XML document (service
//! exceptions, capabilities, GetFeatureInfo bodies).

use std::borrow::Cow;

/// Escape a string for use as XML (or HTML) element text or as a quoted
/// attribute value: `&`, `<`, `>`, `"` and `'` become entity references.
///
/// Characters that XML 1.0 does not allow at all (C0 controls other than tab,
/// LF and CR, plus U+FFFE / U+FFFF) cannot be represented even as character
/// references, so they are replaced with U+FFFD. Without that a request value
/// containing e.g. `%00` would still make the document ill-formed.
///
/// Borrows when nothing needs changing.
pub fn xml_escape(input: &str) -> Cow<'_, str> {
    fn needs_work(c: char) -> bool {
        matches!(c, '&' | '<' | '>' | '"' | '\'') || !is_xml_char(c)
    }
    if !input.chars().any(needs_work) {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len() + 16);
    for c in input.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if !is_xml_char(c) => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// XML 1.0 `Char` production (surrogates cannot occur in a Rust `char`).
fn is_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_borrowed_unchanged() {
        let s = "Layer 'x' — 500 mb, 2 m above ground (°C)".replace('\'', "");
        assert!(matches!(xml_escape(&s), Cow::Borrowed(_)));
        assert_eq!(xml_escape(&s), s);
    }

    #[test]
    fn the_five_special_characters_are_escaped() {
        assert_eq!(
            xml_escape(r#"a<b>&"c"'d'"#),
            "a&lt;b&gt;&amp;&quot;c&quot;&apos;d&apos;"
        );
        // already-escaped input is escaped again (no double-decoding on the way out)
        assert_eq!(xml_escape("&amp;"), "&amp;amp;");
    }

    #[test]
    fn characters_xml_cannot_carry_are_replaced() {
        assert_eq!(
            xml_escape("a\u{0}b\u{1b}c\u{FFFE}d"),
            "a\u{FFFD}b\u{FFFD}c\u{FFFD}d"
        );
        assert_eq!(xml_escape("tab\tnl\ncr\r"), "tab\tnl\ncr\r");
    }

    #[test]
    fn escaped_text_round_trips_through_an_xml_parser() {
        let nasty = r#"x_<script xmlns="http://www.w3.org/1999/xhtml">alert(1)</script>&]]>"#;
        let doc = format!(r#"<a b="{0}">{0}</a>"#, xml_escape(nasty));
        let mut r = quick_xml::Reader::from_str(&doc);
        let mut elements = 0;
        let mut text = String::new();
        let mut attr = String::new();
        loop {
            match r.read_event().expect("well-formed") {
                quick_xml::events::Event::Eof => break,
                quick_xml::events::Event::Start(e) => {
                    elements += 1;
                    for a in e.attributes() {
                        attr = a.unwrap().unescape_value().unwrap().into_owned();
                    }
                }
                quick_xml::events::Event::Text(t) => text.push_str(&t.unescape().unwrap()),
                _ => {}
            }
        }
        assert_eq!(elements, 1, "request text must not create elements");
        assert_eq!(text, nasty);
        assert_eq!(attr, nasty);
    }
}
