//! Turns documentation comments into Markdown: plain text, the XML of RAD Studio, PasDoc and the
//! tags of Doxygen and Javadoc.

/// `text` is a comment without its signs, as in
/// [`crate::semantics::Semantics::documentation`].
pub fn markdown(text: &str) -> String {
    let mut documentation = Documentation::default();
    if is_xml(text) {
        read_xml(text, &mut documentation);
    } else {
        read_tags(text, &mut documentation);
    }
    documentation.render()
}

#[derive(Debug, Default)]
struct Documentation {
    description: String,
    parameters: Vec<(String, String)>,
    returns: String,
    exceptions: Vec<(String, String)>,
    /// Finished lines such as `**See also:** ...`.
    notes: Vec<String>,
}

impl Documentation {
    fn render(self) -> String {
        let mut parts = Vec::new();
        let description = tidy(&self.description);
        if !description.is_empty() {
            parts.push(description);
        }
        for (title, entries) in [
            ("Parameters", &self.parameters),
            ("Exceptions", &self.exceptions),
        ] {
            if entries.is_empty() {
                continue;
            }
            let mut lines = vec![format!("**{title}**\n")];
            for (name, text) in entries {
                let text = tidy(text).replace('\n', "\n  ");
                lines.push(if text.is_empty() {
                    format!("- `{name}`")
                } else {
                    format!("- `{name}`: {text}")
                });
            }
            parts.push(lines.join("\n"));
        }
        let returns = tidy(&self.returns);
        if !returns.is_empty() {
            parts.push(format!("**Returns:** {returns}"));
        }
        for note in &self.notes {
            let note = tidy(note);
            if !note.is_empty() {
                parts.push(note);
            }
        }
        parts.join("\n\n")
    }
}

/// Removes blanks around the text and more than one empty line in a row. Other line breaks become
/// hard ones: the lines of comments are lists and tables more often than text.
fn tidy(text: &str) -> String {
    let mut result = String::new();
    let mut empty_lines = 0;
    let mut in_code = false;
    for line in text.trim().lines() {
        let is_fence = line.trim_start().starts_with("```");
        if in_code {
            result.push('\n');
            result.push_str(line);
            in_code = !is_fence;
            continue;
        }
        if line.trim().is_empty() {
            empty_lines += 1;
            continue;
        }
        let line = line.trim_end();
        let is_item = ["- ", "* "]
            .iter()
            .any(|bullet| line.trim_start().starts_with(bullet));
        if !result.is_empty() {
            result.push_str(match empty_lines {
                0 if is_item => "\n",
                0 => "  \n",
                _ => "\n\n",
            });
        }
        result.push_str(if empty_lines == 0 && !is_item {
            line.trim_start()
        } else {
            line
        });
        empty_lines = 0;
        in_code = is_fence;
    }
    result
}

/// Keeps Markdown from interpreting what is no markup in Pascal comments.
fn push_escaped(output: &mut String, text: &str) {
    let mut previous = output.chars().next_back().unwrap_or('\n');
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        let next = characters.peek().copied().unwrap_or('\n');
        let is_markup = match character {
            '\\' | '<' | '[' => true,
            '*' => next != ' ' || !line_of(output).trim().is_empty(),
            '_' => !(previous.is_alphanumeric() && next.is_alphanumeric()),
            '#' | '>' => output.is_empty() || output.ends_with('\n'),
            _ => false,
        };
        if is_markup {
            output.push('\\');
        }
        output.push(character);
        previous = character;
    }
}

/// The unfinished last line.
fn line_of(output: &str) -> &str {
    output.rsplit('\n').next().unwrap_or_default()
}

fn code(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        String::new()
    } else if text.contains('`') {
        format!("`` {text} ``")
    } else {
        format!("`{text}`")
    }
}

fn code_block(text: &str) -> String {
    let lines: Vec<&str> = text.trim_matches(['\n', '\r']).lines().collect();
    let indent = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    let lines: Vec<&str> = lines
        .iter()
        .map(|line| line.get(indent..).unwrap_or_default())
        .collect();
    format!("\n\n```pascal\n{}\n```\n\n", lines.join("\n").trim_end())
}

// ---------------------------------------------------------------------------------------------
// XML
// ---------------------------------------------------------------------------------------------

const XML_TAGS: [&str; 8] = [
    "<summary",
    "<param",
    "<returns",
    "<remarks",
    "<see",
    "<para",
    "<exception",
    "<value",
];

fn is_xml(text: &str) -> bool {
    XML_TAGS.iter().any(|tag| text.contains(tag))
}

struct XmlTag<'a> {
    name: &'a str,
    attributes: &'a str,
    is_end: bool,
    is_empty: bool,
}

impl<'a> XmlTag<'a> {
    /// The tag at the start of the text, and its length.
    fn parse(text: &'a str) -> Option<(Self, usize)> {
        let content = text.strip_prefix('<')?;
        let is_end = content.starts_with('/');
        let content = content.strip_prefix('/').unwrap_or(content);
        let length = content.find('>')?;
        let inner = content.get(..length)?;
        if !inner.starts_with(|first: char| first.is_ascii_alphabetic()) {
            return None;
        }
        let is_empty = inner.ends_with('/');
        let inner = inner.trim_end_matches('/');
        let (name, attributes) = inner.split_once(char::is_whitespace).unwrap_or((inner, ""));
        let tag = XmlTag {
            name,
            attributes,
            is_end,
            is_empty,
        };
        Some((tag, 1 + usize::from(is_end) + length + 1))
    }

    fn attribute(&self, name: &str) -> &'a str {
        let value = self.attributes.split_once(name).and_then(|(_, rest)| {
            let rest = rest.trim_start().strip_prefix('=')?.trim_start();
            let quote = rest
                .chars()
                .next()
                .filter(|quote| ['"', '\''].contains(quote))?;
            rest.get(1..)?.split(quote).next()
        });
        value.unwrap_or_default()
    }
}

fn unescape_xml(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// `System.SysUtils.Format` or `T:System.String`: only the name matters.
fn reference_name(reference: &str) -> &str {
    reference
        .split_once(':')
        .map_or(reference, |(_, name)| name)
}

fn read_xml(text: &str, documentation: &mut Documentation) {
    // Where the text goes, and what the sections around it are called.
    let mut output = String::new();
    let mut open: Vec<(&str, String, String)> = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let length = rest.find('<').unwrap_or(rest.len());
        let (content, tail) = rest.split_at(length);
        // Line breaks mean nothing in XML.
        for (index, word) in content.split(char::is_whitespace).enumerate() {
            if index > 0 && !output.is_empty() && !output.ends_with([' ', '\n']) {
                output.push(' ');
            }
            push_escaped(&mut output, &unescape_xml(word));
        }
        rest = tail;
        let Some((tag, length)) = XmlTag::parse(rest) else {
            if let Some(tail) = rest.strip_prefix('<') {
                push_escaped(&mut output, "<");
                rest = tail;
            }
            continue;
        };
        rest = rest.get(length..).unwrap_or_default();
        let is_section = matches!(
            tag.name,
            "summary"
                | "param"
                | "returns"
                | "remarks"
                | "exception"
                | "value"
                | "typeparam"
                | "permission"
                | "example"
        );
        match tag.name {
            _ if is_section && !tag.is_end && !tag.is_empty => {
                let name = match tag.name {
                    "exception" => tag.attribute("cref"),
                    _ => tag.attribute("name"),
                };
                open.push((
                    tag.name,
                    reference_name(name).to_owned(),
                    std::mem::take(&mut output),
                ));
            }
            _ if is_section && tag.is_end => {
                let Some((section, name, outer)) = open.pop() else {
                    continue;
                };
                let content = std::mem::replace(&mut output, outer);
                match section {
                    "param" | "typeparam" => documentation.parameters.push((name, content)),
                    "exception" => documentation.exceptions.push((name, content)),
                    "returns" => documentation.returns.push_str(&content),
                    _ => {
                        output.push_str("\n\n");
                        output.push_str(content.trim());
                        output.push_str("\n\n");
                    }
                }
            }
            "see" | "seealso" if !tag.is_end => {
                output.push_str(&code(reference_name(tag.attribute("cref"))));
            }
            "paramref" | "typeparamref" => output.push_str(&code(tag.attribute("name"))),
            "c" | "code" if !tag.is_end => {
                let closing = format!("</{}>", tag.name);
                let end = rest.find(&closing).unwrap_or(rest.len());
                let (content, tail) = rest.split_at(end);
                let content = unescape_xml(content);
                output.push_str(&match tag.name {
                    "c" => code(&content),
                    _ => code_block(&content),
                });
                rest = tail.get(closing.len()..).unwrap_or_default();
            }
            "para" => output.push_str("\n\n"),
            "br" => output.push('\n'),
            "item" if !tag.is_end => output.push_str("\n- "),
            "list" => output.push_str("\n\n"),
            "b" => output.push_str("**"),
            "i" => output.push('*'),
            _ => {}
        }
    }
    // Sections without an end.
    while let Some((_, _, outer)) = open.pop() {
        let content = std::mem::replace(&mut output, outer);
        output.push_str(&content);
    }
    documentation.description = output;
}

// ---------------------------------------------------------------------------------------------
// PasDoc, Doxygen and plain text
// ---------------------------------------------------------------------------------------------

/// Where the text behind a tag ends that has no parentheses: at the next one or at an empty line.
fn end_of_section(text: &str) -> usize {
    let mut length = 0;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        let trimmed = line.trim();
        let is_tag = trimmed
            .strip_prefix(['@', '\\'])
            .and_then(|tag| tag.chars().next())
            .is_some_and(char::is_alphabetic);
        if index > 0 && (trimmed.is_empty() || is_tag) {
            break;
        }
        length += line.len();
    }
    length
}

/// The content of the parentheses at the start of the text and its length with them.
fn parenthesized(text: &str) -> Option<(&str, usize)> {
    if !text.starts_with('(') {
        return None;
    }
    // `@longCode(# ... #)` can contain anything.
    if let Some(content) = text.strip_prefix("(#") {
        let end = content.find("#)")?;
        return Some((content.get(..end)?, end + 4));
    }
    let mut depth = 0usize;
    for (offset, character) in text.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((text.get(1..offset)?, offset + 1));
                }
            }
            _ => {}
        }
    }
    None
}

fn first_word(text: &str) -> (&str, &str) {
    let text = text.trim_start();
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    text.split_at(end)
}

fn nested(text: &str) -> String {
    let mut documentation = Documentation::default();
    read_tags(text, &mut documentation);
    documentation.render()
}

fn read_tags(text: &str, documentation: &mut Documentation) {
    let mut output = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let length = rest.find(['@', '\\', '\n']).unwrap_or(rest.len());
        let (content, tail) = rest.split_at(length);
        push_escaped(&mut output, content.trim_end_matches('\r'));
        rest = tail;
        if let Some(tail) = rest.strip_prefix('\n') {
            output.push('\n');
            rest = tail;
            continue;
        }
        let Some(sign) = rest.chars().next() else {
            break;
        };
        let behind = rest.get(sign.len_utf8()..).unwrap_or_default();
        let word_length = behind
            .find(|character: char| !character.is_alphanumeric())
            .unwrap_or(behind.len());
        let (word, behind_word) = behind.split_at(word_length);
        let is_at_word = output
            .chars()
            .next_back()
            .is_none_or(|previous| !previous.is_alphanumeric());
        match read_tag(word, behind_word, documentation).filter(|_| is_at_word) {
            Some((markup, length)) => {
                output.push_str(&markup);
                rest = behind_word.get(length..).unwrap_or_default();
            }
            None => {
                push_escaped(&mut output, sign.encode_utf8(&mut [0; 4]));
                rest = behind;
            }
        }
    }
    documentation.description.push_str(&output);
}

/// The Markdown for a tag, and how much of the text behind its name it takes. `None` when the word is
/// no tag.
fn read_tag(
    word: &str,
    behind: &str,
    documentation: &mut Documentation,
) -> Option<(String, usize)> {
    let argument = parenthesized(behind);
    // The argument in parentheses, or for the tags with sections the rest of the section.
    let section = || {
        argument.unwrap_or_else(|| {
            let length = end_of_section(behind);
            (behind.get(..length).unwrap_or_default(), length)
        })
    };
    let nothing = |length: usize| Some((String::new(), length));
    match word.to_ascii_lowercase().as_str() {
        "param" | "tparam" | "arg" => {
            let (content, length) = section();
            let content = content
                .strip_prefix("[in]")
                .or_else(|| content.strip_prefix("[out]"))
                .or_else(|| content.strip_prefix("[in,out]"))
                .unwrap_or(content);
            let (name, text) = first_word(content);
            let text = text
                .trim_start()
                .trim_start_matches(['-', ':'])
                .trim_start();
            documentation
                .parameters
                .push((name.trim_end_matches([':', ',']).to_owned(), nested(text)));
            nothing(length)
        }
        "return" | "returns" | "result" => {
            let (content, length) = section();
            documentation.returns.push_str(&nested(content));
            nothing(length)
        }
        "raises" | "raise" | "throws" | "throw" | "exception" => {
            let (content, length) = section();
            let (name, text) = first_word(content);
            documentation
                .exceptions
                .push((name.to_owned(), nested(text)));
            nothing(length)
        }
        "abstract" | "brief" | "short" | "details" | "remarks" => match argument {
            Some((content, length)) => Some((format!("{}\n\n", nested(content)), length)),
            None => nothing(0),
        },
        "see" | "seealso" | "sa" => {
            let (content, length) = section();
            let (name, text) = first_word(content);
            documentation
                .notes
                .push(format!("**See also:** {} {}", code(name), nested(text)));
            nothing(length)
        }
        "author" | "since" | "version" | "created" | "lastmod" | "cvs" => {
            let (content, length) = section();
            let title = word.get(..1)?.to_ascii_uppercase() + word.get(1..)?;
            documentation
                .notes
                .push(format!("**{title}:** {}", nested(content)));
            nothing(length)
        }
        "note" | "warning" | "deprecated" => {
            let (content, length) = section();
            let title = word.get(..1)?.to_ascii_uppercase() + word.get(1..)?;
            documentation
                .notes
                .push(format!("**{title}** {}", nested(content)));
            nothing(length)
        }
        "link" | "code" | "p" | "c" | "ref" => match argument {
            Some((content, length)) => {
                // `@link(TFoo.Bar the method)`
                let (name, text) = first_word(content);
                let is_link = matches!(word, "link" | "ref") && !text.trim().is_empty();
                Some((code(if is_link { name } else { content }), length))
            }
            None => {
                let (name, _) = first_word(behind);
                let length = behind.len() - behind.trim_start().len() + name.len();
                (!name.is_empty()).then(|| (code(name), length))
            }
        },
        "bold" | "b" => {
            argument.map(|(content, length)| (format!("**{}**", nested(content)), length))
        }
        "italic" | "i" | "em" => {
            argument.map(|(content, length)| (format!("*{}*", nested(content)), length))
        }
        "longcode" | "preformatted" => {
            argument.map(|(content, length)| (code_block(content), length))
        }
        "unorderedlist" | "orderedlist" | "definitionlist" => {
            argument.map(|(content, length)| (format!("\n\n{}\n\n", nested(content)), length))
        }
        "item" | "li" => match argument {
            Some((content, length)) => Some((format!("\n- {}", nested(content)), length)),
            None => Some(("\n- ".to_owned(), 0)),
        },
        "itemlabel" => {
            argument.map(|(content, length)| (format!("\n- **{}**", nested(content)), length))
        }
        "br" => Some(("\n".to_owned(), 0)),
        "nil" | "true" | "false" => Some((code(word), 0)),
        "exclude" | "inherited" | "name" | "classname" => nothing(0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text() {
        assert_eq!(markdown("Draws the *frame*."), "Draws the \\*frame\\*.");
        assert_eq!(
            markdown("Modes:\n* fast\n* slow_mode and _x\n\n\n\nEnd <b>"),
            "Modes:\n* fast\n* slow_mode and \\_x\n\nEnd \\<b>"
        );
        assert_eq!(markdown("mail me@example.org"), "mail me@example.org");
        assert_eq!(markdown("C:\\Temp"), "C:\\\\Temp");
    }

    #[test]
    fn xml() {
        let text = "<summary>\n  Opens a <c>TFile</c>.\n  Uses <see cref=\"T:Classes.TStream\"/>.\n\
                    </summary>\n<param name=\"Name\">The file &amp; path</param>\n\
                    <param name=\"Mode\"/>\n<returns>True if <paramref name=\"Name\"/> exists</returns>\n\
                    <exception cref=\"EFOpenError\">When missing</exception>\n\
                    <remarks><para>First</para><para>Second</para></remarks>";
        assert_eq!(
            markdown(text),
            "Opens a `TFile`. Uses `Classes.TStream`.\n\nFirst\n\nSecond\n\n\
             **Parameters**\n\n- `Name`: The file & path\n\n\
             **Exceptions**\n\n- `EFOpenError`: When missing\n\n\
             **Returns:** True if `Name` exists"
        );
        // Broken markup must not lose text.
        assert_eq!(markdown("<summary>Never closed < 5"), "Never closed \\< 5");
    }

    #[test]
    fn pasdoc() {
        let text = "@abstract(Opens a file.)\nUse @link(TFoo.Close) or @code(Free (now)).\n\
                    @param(Name the @bold(full) name)\n@returns(@true when done)\n\
                    @raises(EFoo if broken)\n@unorderedList(@item(One) @item(Two))\n\
                    @longCode(#\n  if a then\n    b;\n#)\n@seealso(TBar)";
        assert_eq!(
            markdown(text),
            "Opens a file.\n\nUse `TFoo.Close` or `Free (now)`.\n\n- One\n- Two\n\n\
             ```pascal\nif a then\n  b;\n```\n\n\
             **Parameters**\n\n- `Name`: the **full** name\n\n\
             **Exceptions**\n\n- `EFoo`: if broken\n\n\
             **Returns:** `true` when done\n\n**See also:** `TBar`"
        );
    }

    #[test]
    fn doxygen() {
        let text = "@brief Opens a file\n@param Name the name\n  of the file\n\\param[in] Mode - how\n\
                    @return the handle";
        assert_eq!(
            markdown(text),
            "Opens a file\n\n**Parameters**\n\n- `Name`: the name  \n  of the file\n- `Mode`: how\n\n\
             **Returns:** the handle"
        );
    }

    #[test]
    fn unbalanced_tags_end() {
        assert_eq!(markdown("@code(never"), "`(never`");
        assert_eq!(markdown("@"), "@");
        assert_eq!(markdown("@param"), "**Parameters**\n\n- ``");
    }
}
