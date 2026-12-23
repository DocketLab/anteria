//! Text of XML events, shared by the readers of the outside services' XML.
//!
//! `quick-xml` gives the text of an element in pieces: plain text, CDATA sections, and each
//! `&…;` reference as an event of its own. [`text`] reads all three the same way.

use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::attributes::Attribute;
use quick_xml::events::Event;
use quick_xml::XmlVersion;
use std::borrow::Cow;

/// The text `ev` adds to the element it is in, `None` for an event that is not text. An entity
/// other than XML's own five (a document type would have to define it) is an error, as is a
/// reference to a character that does not exist.
pub fn text<'a>(ev: &'a Event<'_>) -> Option<Result<Cow<'a, str>, String>> {
    Some(Ok(match ev {
        Event::Text(t) => t.xml10_content(),
        Event::CData(t) => t.xml10_content(),
        Event::GeneralRef(r) => match r.resolve_char_ref() {
            Ok(Some(c)) => c.to_string().into(),
            Ok(None) => match resolve_predefined_entity(r) {
                Some(s) => s.into(),
                None => return Some(Err(format!("unknown entity &{};", &**r))),
            },
            Err(e) => return Some(Err(e.to_string())),
        },
        _ => return None,
    }))
}

/// The value of an attribute, references resolved; `None` when it cannot be read.
pub fn value(a: &Attribute) -> Option<String> {
    a.normalized_value(XmlVersion::Implicit1_0).ok().map(Cow::into_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(xml: &str) -> Result<String, String> {
        let mut r = quick_xml::Reader::from_str(xml);
        let mut out = String::new();
        loop {
            let ev = r.read_event().map_err(|e| e.to_string())?;
            if let Event::Eof = ev {
                return Ok(out);
            }
            if let Some(t) = text(&ev) {
                out.push_str(&t?);
            }
        }
    }

    #[test]
    fn text_is_read_across_references_and_cdata() {
        assert_eq!(
            all("<a>R&amp;D &lt; 5 &#181;m &#xB5;<![CDATA[ & <b>]]></a>").unwrap(),
            "R&D < 5 µm µ & <b>"
        );
        assert!(all("<a>&nbsp;</a>").unwrap_err().contains("&nbsp;"));
        assert!(all("<a>&#x110000;</a>").is_err());
    }
}
