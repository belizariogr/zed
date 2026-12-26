//! Reading the XML files of Lazarus (`Laz2_XMLCfg`) and MSBuild.

use std::{borrow::Cow, path::Path};

use anyhow::{Context as _, Result};
use roxmltree::{Document, Node};

use super::files::read_text;

/// Bounds the nesting of elements: roxmltree is safe at any depth, our own walks are not.
const MAXIMUM_DEPTH: usize = 200;

pub struct XmlFile {
    text: String,
}

impl XmlFile {
    pub fn read(path: &Path) -> Result<Self> {
        let text = read_text(path).with_context(|| format!("failed to read {}", path.display()))?;
        Ok(Self { text })
    }

    #[cfg(test)]
    pub fn from_text(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }

    pub fn parse(&self) -> Result<Document<'_>> {
        // Leading blanks in front of the declaration are an error in XML, but Lazarus ignores them.
        let document = Document::parse(self.text.trim_start())?;
        Ok(document)
    }
}

/// The attribute with the exact text of the file. The parser replaces line breaks in attributes by
/// blanks as the standard demands, but Lazarus writes the `Conditionals` scripts, whose `//`
/// comments end at the line break, into attributes.
pub fn attribute(node: Node, name: &str) -> Option<String> {
    let attribute = node
        .attributes()
        .find(|attribute| attribute.name().eq_ignore_ascii_case(name))?;
    let raw = node.document().input_text().get(attribute.range_value());
    match raw {
        Some(raw) if raw.contains(['\n', '\r', '\t']) => Some(unescape(raw).into_owned()),
        _ => Some(attribute.value().to_owned()),
    }
}

fn unescape(text: &str) -> Cow<'_, str> {
    if !text.contains('&') {
        return Cow::Borrowed(text);
    }
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        let (before, reference) = rest.split_at(start);
        result.push_str(before);
        let decoded = reference.find(';').and_then(|end| {
            let character = decode_reference(reference.get(1..end)?)?;
            Some((character, reference.get(end + 1..)?))
        });
        match decoded {
            Some((character, after)) => {
                result.push(character);
                rest = after;
            }
            None => {
                result.push('&');
                rest = reference.get(1..).unwrap_or_default();
            }
        }
    }
    result.push_str(rest);
    Cow::Owned(result)
}

fn decode_reference(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hexadecimal) => u32::from_str_radix(hexadecimal, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(code)
        }
    }
}

pub fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children()
        .find(|child| child.is_element() && child.tag_name().name().eq_ignore_ascii_case(name))
}

/// Follows a path of element names separated by `/`.
pub fn descend<'a, 'input>(node: Node<'a, 'input>, path: &str) -> Option<Node<'a, 'input>> {
    path.split('/')
        .filter(|name| !name.is_empty())
        .try_fold(node, child)
}

/// The `Value` attribute of the element at `path`.
pub fn value(node: Node, path: &str) -> Option<String> {
    attribute(descend(node, path)?, "Value")
}

pub fn text_value(node: Node, path: &str) -> String {
    value(node, path).unwrap_or_default()
}

pub fn boolean_value(node: Node, path: &str, default: bool) -> bool {
    match value(node, path) {
        Some(text) if text.eq_ignore_ascii_case("true") => true,
        Some(text) if text.eq_ignore_ascii_case("false") => false,
        _ => default,
    }
}

pub fn number_value(node: Node, path: &str) -> Option<i64> {
    value(node, path)?.trim().parse().ok()
}

/// The entries of a list. Old files write `<Item1/>`, `<Item2/>` ... and a `Count`, new ones repeat
/// `<Item/>`; units of old projects start at `<Unit0/>`.
pub fn list_items<'a, 'input: 'a>(
    list: Option<Node<'a, 'input>>,
    prefix: &'static str,
) -> impl Iterator<Item = Node<'a, 'input>> {
    list.into_iter()
        .flat_map(|list| list.children())
        .filter(move |child| {
            child.is_element()
                && child
                    .tag_name()
                    .name()
                    .strip_prefix(prefix)
                    .is_some_and(|number| number.bytes().all(|byte| byte.is_ascii_digit()))
        })
}

/// All elements below `node` with this name, in document order.
pub fn elements_named<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Vec<Node<'a, 'input>> {
    let mut result = Vec::new();
    collect_named(node, name, 0, &mut result);
    result
}

fn collect_named<'a, 'input>(
    node: Node<'a, 'input>,
    name: &str,
    depth: usize,
    result: &mut Vec<Node<'a, 'input>>,
) {
    if depth > MAXIMUM_DEPTH {
        return;
    }
    for child in node.children().filter(Node::is_element) {
        if child.tag_name().name().eq_ignore_ascii_case(name) {
            result.push(child);
        }
        collect_named(child, name, depth + 1, result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_keep_line_breaks() -> Result<()> {
        let file = XmlFile::from_text(
            "\n<?xml version=\"1.0\"?><A><B Value=\"// one&#x41;\nif a&lt;&gt;&apos;b&apos; &amp; &unknown\"/></A>"
                .replace("&unknown", "x"),
        );
        let document = file.parse()?;
        assert_eq!(
            value(document.root_element(), "B").as_deref(),
            Some("// oneA\nif a<>'b' & x")
        );
        assert_eq!(unescape("a &b; & &#0x; c"), "a &b; & &#0x; c");
        Ok(())
    }

    #[test]
    fn lists_accept_both_layouts() -> Result<()> {
        let file = XmlFile::from_text(
            "<A><L Count=\"2\"><Item1 V=\"a\"/><Item2 V=\"b\"/><ItemX/></L><M><Item V=\"c\"/><Item V=\"d\"/></M></A>",
        );
        let document = file.parse()?;
        let read = |list| -> Vec<String> {
            list_items(child(document.root_element(), list), "Item")
                .filter_map(|item| attribute(item, "V"))
                .collect()
        };
        assert_eq!(read("L"), ["a", "b"]);
        assert_eq!(read("M"), ["c", "d"]);
        assert!(read("N").is_empty());
        Ok(())
    }

    #[test]
    fn malformed_files_are_errors() {
        for text in ["", "<A>", "<A><B></A>", "<A b=c/>", "not xml"] {
            assert!(XmlFile::from_text(text).parse().is_err(), "{text}");
        }
        let deep = "<a>".repeat(50_000) + &"</a>".repeat(50_000);
        let file = XmlFile::from_text(deep);
        if let Ok(document) = file.parse() {
            assert!(elements_named(document.root_element(), "b").is_empty());
        }
    }
}
