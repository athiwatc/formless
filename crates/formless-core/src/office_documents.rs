use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashSet;
use std::io::{Cursor, Read};

const MAX_OFFICE_ENTRIES: usize = 256;
const MAX_OFFICE_XML_BYTES: u64 = 8 * 1024 * 1024;
const MAX_EXTRACTED_CHARS: usize = 1_000_000;
const MAX_EXTRACTED_BYTES: usize = MAX_EXTRACTED_CHARS * 4;
const MAX_XML_DEPTH: usize = 256;

#[derive(Clone, Copy)]
enum Format {
    Word,
    OpenDocument,
}

pub(crate) fn extract(name: &str, bytes: &[u8]) -> Result<Option<String>> {
    let (format, member) = match name
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "docx" => (Format::Word, "word/document.xml"),
        "odt" => (Format::OpenDocument, "content.xml"),
        _ => return Ok(None),
    };
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .context("Office document is not a readable ZIP package")?;
    if archive.len() > MAX_OFFICE_ENTRIES {
        bail!("Office document has too many ZIP entries");
    }
    let xml = read_xml_member(&mut archive, member)?;
    let text = extract_xml_text(&xml, format)?;
    if text.chars().count() > MAX_EXTRACTED_CHARS {
        bail!("Office document text exceeds the 1,000,000 character extraction limit");
    }
    Ok(Some(text))
}

fn read_xml_member(archive: &mut zip::ZipArchive<Cursor<&[u8]>>, member: &str) -> Result<String> {
    let mut file = archive
        .by_name(member)
        .with_context(|| format!("Office document is missing {member}"))?;
    if file.size() > MAX_OFFICE_XML_BYTES {
        bail!("Office document XML exceeds the 8 MiB extraction limit");
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_OFFICE_XML_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("Office document XML could not be decompressed")?;
    if bytes.len() as u64 > MAX_OFFICE_XML_BYTES {
        bail!("Office document XML exceeds the 8 MiB extraction limit");
    }
    String::from_utf8(bytes).context("Office document XML is not UTF-8")
}

fn extract_xml_text(xml: &str, format: Format) -> Result<String> {
    let xml = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    let mut output = String::new();
    let mut stack = Vec::new();
    let mut cursor = 0;
    let mut root_seen = false;
    let mut declaration_seen = false;
    let mut word_text = false;
    let mut word_run_depth = 0usize;
    let mut paragraph_depth = 0usize;
    let mut odt_ignored_depth = 0usize;
    let mut word_table_depth = 0usize;
    while cursor < xml.len() {
        let tag_start = xml[cursor..]
            .find('<')
            .map(|at| cursor + at)
            .unwrap_or(xml.len());
        if tag_start > cursor {
            let raw_text = &xml[cursor..tag_start];
            if raw_text.contains("]]>") {
                bail!("Office document XML contains an invalid CDATA terminator");
            }
            let decoded = decode_entities(raw_text)?;
            if stack.is_empty() {
                if !decoded
                    .chars()
                    .all(|ch| matches!(ch, ' ' | '\t' | '\r' | '\n'))
                {
                    bail!("Office document XML contains text outside its root element");
                }
            } else if capture_text(format, word_text, paragraph_depth, odt_ignored_depth) {
                append_limited(&mut output, &decoded)?;
            }
        }
        if tag_start == xml.len() {
            break;
        }
        if xml[tag_start..].starts_with("<!--") {
            let end = xml[tag_start + 4..]
                .find("-->")
                .map(|offset| tag_start + 4 + offset)
                .ok_or_else(|| anyhow!("Office document XML contains an unterminated comment"))?;
            let comment = &xml[tag_start + 4..end];
            validate_xml_chars(comment)?;
            if comment.contains("--") {
                bail!("Office document XML contains an invalid comment");
            }
            cursor = end + 3;
            continue;
        }
        if xml[tag_start..].starts_with("<![CDATA[") {
            if stack.is_empty() {
                bail!("Office document XML contains CDATA outside its root element");
            }
            let content_start = tag_start + "<![CDATA[".len();
            let end = xml[content_start..]
                .find("]]>")
                .map(|offset| content_start + offset)
                .ok_or_else(|| {
                    anyhow!("Office document XML contains an unterminated CDATA section")
                })?;
            let content = &xml[content_start..end];
            validate_xml_chars(content)?;
            if capture_text(format, word_text, paragraph_depth, odt_ignored_depth) {
                append_limited(&mut output, content)?;
            }
            cursor = end + 3;
            continue;
        }
        let tag_end = tag_end(xml, tag_start)?;
        let raw_tag = &xml[tag_start + 1..tag_end];
        cursor = tag_end + 1;
        if raw_tag.starts_with('!') {
            bail!("Office document XML declarations are not supported");
        }
        if raw_tag.starts_with('?') {
            validate_xml_declaration(raw_tag, tag_start, root_seen, declaration_seen)?;
            declaration_seen = true;
            continue;
        }
        let (name, closing, self_closing) = parse_tag(raw_tag)?;
        let local_name = name.rsplit(':').next().unwrap_or(name);
        if closing {
            let opened = stack
                .pop()
                .ok_or_else(|| anyhow!("Office document XML contains an unmatched closing tag"))?;
            if opened != name {
                bail!("Office document XML contains mismatched tags");
            }
            match format {
                Format::Word => match local_name {
                    "tbl" => word_table_depth = word_table_depth.saturating_sub(1),
                    "r" => word_run_depth = word_run_depth.saturating_sub(1),
                    "t" => word_text = false,
                    "p" => separate_paragraph(&mut output),
                    "tc" => separate_cell(&mut output),
                    "tr" => separate_row(&mut output),
                    _ => {}
                },
                Format::OpenDocument => match local_name {
                    "p" | "h" => {
                        paragraph_depth = paragraph_depth.saturating_sub(1);
                        if odt_ignored_depth == 0 {
                            separate_paragraph(&mut output);
                        }
                    }
                    "annotation" | "deletion" => {
                        odt_ignored_depth = odt_ignored_depth.saturating_sub(1);
                    }
                    _ => {}
                },
            }
        } else {
            if stack.is_empty() {
                if root_seen {
                    bail!("Office document XML contains more than one root element");
                }
                root_seen = true;
            }
            if !self_closing {
                stack.push(name.to_string());
                if stack.len() > MAX_XML_DEPTH {
                    bail!("Office document XML exceeds the nesting limit");
                }
            }
            match format {
                Format::Word => match local_name {
                    "tbl" if !self_closing => word_table_depth += 1,
                    "r" if !self_closing => word_run_depth += 1,
                    "t" => word_text = !self_closing,
                    "tab" if word_run_depth > 0 => append_limited(&mut output, "\t")?,
                    "br" | "cr" => append_limited(&mut output, "\n")?,
                    _ => {}
                },
                Format::OpenDocument => match local_name {
                    "p" | "h" if !self_closing => paragraph_depth += 1,
                    "annotation" | "deletion" if !self_closing => odt_ignored_depth += 1,
                    "s" if paragraph_depth > 0 && odt_ignored_depth == 0 => {
                        let count = attribute(raw_tag, "c")
                            .and_then(|value| value.parse::<usize>().ok())
                            .unwrap_or(1)
                            .clamp(1, 100);
                        append_limited(&mut output, &" ".repeat(count))?;
                    }
                    "tab" if paragraph_depth > 0 && odt_ignored_depth == 0 => {
                        append_limited(&mut output, "\t")?
                    }
                    "line-break" if paragraph_depth > 0 && odt_ignored_depth == 0 => {
                        append_limited(&mut output, "\n")?
                    }
                    _ => {}
                },
            }
        }
    }
    if !root_seen {
        bail!("Office document XML has no root element");
    }
    if !stack.is_empty() {
        bail!("Office document XML contains an unclosed tag");
    }
    Ok(output.trim_matches('\n').to_string())
}

fn capture_text(
    format: Format,
    word_text: bool,
    paragraph_depth: usize,
    odt_ignored_depth: usize,
) -> bool {
    match format {
        Format::Word => word_text,
        Format::OpenDocument => paragraph_depth > 0 && odt_ignored_depth == 0,
    }
}

fn tag_end(xml: &str, start: usize) -> Result<usize> {
    let mut quote = None;
    for (offset, ch) in xml[start + 1..].char_indices() {
        if let Some(open) = quote {
            if ch == open {
                quote = None;
            }
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if ch == '>' {
            return Ok(start + 1 + offset);
        }
    }
    Err(anyhow!("Office document XML contains an unterminated tag"))
}

fn parse_tag(raw: &str) -> Result<(&str, bool, bool)> {
    if raw.is_empty() || raw.chars().next().is_some_and(char::is_whitespace) {
        bail!("Office document XML contains an invalid tag");
    }
    let closing = raw.starts_with('/');
    if closing {
        let name = &raw[1..];
        if name.ends_with('/') || name.contains(char::is_whitespace) {
            bail!("Office document XML contains an invalid closing tag");
        }
        validate_qname(name)?;
        return Ok((name, true, false));
    }
    let self_closing = raw.ends_with('/');
    let body = if self_closing {
        &raw[..raw.len() - 1]
    } else {
        raw
    };
    let name_end = body.find(char::is_whitespace).unwrap_or(body.len());
    let name = &body[..name_end];
    validate_qname(name)?;
    validate_attributes(&body[name_end..])?;
    Ok((name, false, self_closing))
}

fn validate_xml_declaration(
    raw: &str,
    tag_start: usize,
    root_seen: bool,
    declaration_seen: bool,
) -> Result<()> {
    let rest = raw
        .strip_prefix("?xml")
        .filter(|rest| rest.chars().next().is_some_and(char::is_whitespace))
        .filter(|rest| rest.ends_with('?'))
        .context("Office document XML contains an unsupported declaration")?;
    if tag_start != 0 || root_seen || declaration_seen {
        bail!("Office document XML declaration is misplaced");
    }
    let attributes = &rest[..rest.len() - 1];
    if attributes.trim().is_empty() {
        bail!("Office document XML declaration is incomplete");
    }
    validate_attributes(attributes)
}

fn validate_attributes(mut rest: &str) -> Result<()> {
    let mut names = HashSet::new();
    loop {
        rest = rest.trim_start_matches(char::is_whitespace);
        if rest.is_empty() {
            return Ok(());
        }
        let name_end = rest
            .find(|ch: char| ch.is_whitespace() || ch == '=')
            .unwrap_or(rest.len());
        let name = &rest[..name_end];
        validate_qname(name)?;
        if !names.insert(name) {
            bail!("Office document XML contains a duplicate attribute");
        }
        rest = rest[name_end..].trim_start_matches(char::is_whitespace);
        rest = rest
            .strip_prefix('=')
            .context("Office document XML contains an invalid attribute")?
            .trim_start_matches(char::is_whitespace);
        let quote = rest
            .chars()
            .next()
            .filter(|ch| matches!(ch, '\'' | '"'))
            .context("Office document XML contains an unquoted attribute")?;
        let after_quote = &rest[quote.len_utf8()..];
        let value_end = after_quote
            .find(quote)
            .context("Office document XML contains an unterminated attribute")?;
        let value = &after_quote[..value_end];
        if value.contains('<') {
            bail!("Office document XML contains an invalid attribute value");
        }
        decode_entities(value)?;
        rest = &after_quote[value_end + quote.len_utf8()..];
    }
}

fn validate_qname(name: &str) -> Result<()> {
    let mut parts = name.split(':');
    let first = parts.next().unwrap_or_default();
    let valid_ncname = |part: &str| {
        let mut chars = part.chars();
        chars
            .next()
            .is_some_and(|first| first == '_' || first.is_alphabetic())
            && chars.all(|ch| ch == '_' || ch == '-' || ch == '.' || ch.is_alphanumeric())
    };
    if !valid_ncname(first)
        || parts.next().is_some_and(|part| !valid_ncname(part))
        || parts.next().is_some()
    {
        bail!("Office document XML contains an invalid name");
    }
    Ok(())
}

fn attribute<'a>(tag: &'a str, local_name: &str) -> Option<&'a str> {
    let mut rest = tag;
    while let Some((_, after_name)) = rest.split_once('=') {
        let name = rest[..rest.len() - after_name.len() - 1]
            .split_whitespace()
            .last()?;
        let quote = after_name.chars().next()?;
        if !matches!(quote, '\'' | '"') {
            return None;
        }
        let value = &after_name[1..];
        let end = value.find(quote)?;
        if name.rsplit(':').next() == Some(local_name) {
            return Some(&value[..end]);
        }
        rest = &value[end + 1..];
    }
    None
}

fn decode_entities(text: &str) -> Result<String> {
    validate_xml_chars(text)?;
    let mut decoded = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(relative) = text[cursor..].find('&') {
        let start = cursor + relative;
        decoded.push_str(&text[cursor..start]);
        let end = text[start..]
            .find(';')
            .map(|relative_end| start + relative_end)
            .filter(|end| *end - start <= 16)
            .ok_or_else(|| anyhow!("Office document XML contains an invalid entity"))?;
        let entity = &text[start + 1..end];
        let ch = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            value if value.starts_with("#x") => u32::from_str_radix(&value[2..], 16)
                .ok()
                .and_then(char::from_u32)
                .ok_or_else(|| {
                    anyhow!("Office document XML contains an invalid character entity")
                })?,
            value if value.starts_with('#') => value[1..]
                .parse::<u32>()
                .ok()
                .and_then(char::from_u32)
                .ok_or_else(|| {
                    anyhow!("Office document XML contains an invalid character entity")
                })?,
            _ => {
                return Err(anyhow!(
                    "Office document XML contains an unsupported entity"
                ))
            }
        };
        if !is_xml_char(ch) {
            bail!("Office document XML contains an invalid character entity");
        }
        decoded.push(ch);
        cursor = end + 1;
    }
    decoded.push_str(&text[cursor..]);
    Ok(decoded)
}

fn validate_xml_chars(text: &str) -> Result<()> {
    if text.chars().any(|ch| !is_xml_char(ch)) {
        bail!("Office document XML contains a forbidden character");
    }
    Ok(())
}

fn is_xml_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF
    )
}

fn append_limited(output: &mut String, value: &str) -> Result<()> {
    if output.len().saturating_add(value.len()) > MAX_EXTRACTED_BYTES {
        bail!("Office document text exceeds the 4 MiB extraction limit");
    }
    output.push_str(value);
    Ok(())
}

fn separate_paragraph(output: &mut String) {
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
}

fn separate_cell(output: &mut String) {
    if output.ends_with('\n') {
        output.pop();
    }
    output.push('\t');
}

fn separate_row(output: &mut String) {
    if output.ends_with('\t') {
        output.pop();
    }
    separate_paragraph(output);
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    fn package(member: &str, content: &str) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(member, SimpleFileOptions::default())
            .unwrap();
        std::io::Write::write_all(&mut writer, content.as_bytes()).unwrap();
        writer.finish().unwrap().into_inner()
    }

    fn package_with_entries(count: usize) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for index in 0..count {
            let member = if index == 0 {
                "word/document.xml".to_string()
            } else {
                format!("extra-{index}.xml")
            };
            writer
                .start_file(member, SimpleFileOptions::default())
                .unwrap();
            if index == 0 {
                std::io::Write::write_all(&mut writer, b"<w:document><w:body/></w:document>")
                    .unwrap();
            }
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn docx_text_is_extracted_without_zip_bytes() {
        let bytes = package(
            "word/document.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?><w:document><w:body><w:p><w:r><w:t>Heading &amp; title</w:t></w:r></w:p><w:p><w:r><w:t>Line</w:t><w:tab/><w:t>two</w:t><w:br/><w:t>three</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>left</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>right</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#,
        );
        assert_eq!(
            extract("fixture.docx", &bytes).unwrap().as_deref(),
            Some("Heading & title\nLine\ttwo\nthree\nleft\tright")
        );
    }

    #[test]
    fn empty_word_table_cells_preserve_column_positions() {
        let bytes = package(
            "word/document.xml",
            "<w:document><w:body><w:tbl><w:tr><w:tc><w:p></w:p></w:tc><w:tc><w:p><w:r><w:t>middle</w:t></w:r></w:p></w:tc><w:tc><w:p></w:p></w:tc><w:tc><w:p><w:r><w:t>last</w:t></w:r></w:p></w:tc><w:tc><w:p></w:p></w:tc></w:tr></w:tbl></w:body></w:document>",
        );
        assert_eq!(
            extract("fixture.docx", &bytes).unwrap().as_deref(),
            Some("\tmiddle\t\tlast\t")
        );
    }

    #[test]
    fn word_tab_stop_settings_are_not_extracted_as_text() {
        let bytes = package(
            "word/document.xml",
            "<w:document><w:body><w:p><w:pPr><w:tabs><w:tab w:val=\"left\" w:pos=\"720\"/></w:tabs></w:pPr><w:r><w:t>typed</w:t><w:tab/><w:t>tab</w:t></w:r></w:p></w:body></w:document>",
        );
        assert_eq!(
            extract("fixture.docx", &bytes).unwrap().as_deref(),
            Some("typed\ttab")
        );
    }

    #[test]
    fn odt_paragraphs_and_basic_spacing_are_extracted() {
        let bytes = package(
            "content.xml",
            r#"<office:document-content><text:h>Title</text:h><text:p>Hello <text:span>world</text:span><text:s text:c="2"/>again<text:tab/>there</text:p></office:document-content>"#,
        );
        assert_eq!(
            extract("fixture.odt", &bytes).unwrap().as_deref(),
            Some("Title\nHello world  again\tthere")
        );
    }

    #[test]
    fn odt_annotations_and_tracked_deletions_are_not_main_text() {
        let bytes = package(
            "content.xml",
            r#"<office:document-content><text:p>Keep <text:span>this</text:span><office:annotation><text:s text:c="2"/><text:tab/><text:line-break/><text:p>inline comment noise</text:p></office:annotation></text:p><office:annotation><text:p>sibling comment noise</text:p></office:annotation><text:tracked-changes><text:changed-region><text:deletion><text:p>deleted noise</text:p></text:deletion></text:changed-region></text:tracked-changes><text:p>and this</text:p></office:document-content>"#,
        );
        assert_eq!(
            extract("fixture.odt", &bytes).unwrap().as_deref(),
            Some("Keep this\nand this")
        );
    }

    #[test]
    fn unsupported_formats_are_not_read_as_text() {
        assert_eq!(extract("fixture.xlsx", b"PK\x03\x04").unwrap(), None);
    }

    #[test]
    fn decompressed_xml_is_bounded_before_extraction() {
        let content = format!(
            "<w:document><w:body><w:p><w:r><w:t>{}</w:t></w:r></w:p></w:body></w:document>",
            "x".repeat(MAX_OFFICE_XML_BYTES as usize + 1)
        );
        let bytes = package("word/document.xml", &content);
        let error = extract("fixture.docx", &bytes).unwrap_err();
        assert!(error.to_string().contains("8 MiB extraction limit"));
    }

    #[test]
    fn malformed_nesting_entities_and_declarations_are_rejected() {
        let malformed = package(
            "word/document.xml",
            "<w:document><w:body></w:document></w:body>",
        );
        assert!(extract("fixture.docx", &malformed)
            .unwrap_err()
            .to_string()
            .contains("mismatched tags"));

        let incomplete = package("word/document.xml", "<w:document><w:body>");
        assert!(extract("fixture.docx", &incomplete)
            .unwrap_err()
            .to_string()
            .contains("unclosed tag"));

        let entity = package(
            "word/document.xml",
            "<w:document><w:body><w:p><w:r><w:t>&custom;</w:t></w:r></w:p></w:body></w:document>",
        );
        assert!(extract("fixture.docx", &entity)
            .unwrap_err()
            .to_string()
            .contains("unsupported entity"));

        let dtd = package(
            "word/document.xml",
            "<!DOCTYPE w:document [<!ENTITY custom \"unsafe\">]><w:document><w:body/></w:document>",
        );
        assert!(extract("fixture.docx", &dtd)
            .unwrap_err()
            .to_string()
            .contains("declarations"));
    }

    #[test]
    fn zip_entry_count_and_required_member_are_bounded() {
        let too_many = package_with_entries(MAX_OFFICE_ENTRIES + 1);
        assert!(extract("fixture.docx", &too_many)
            .unwrap_err()
            .to_string()
            .contains("too many ZIP entries"));

        let missing = package("other.xml", "<root/>");
        for name in ["fixture.docx", "fixture.odt"] {
            assert!(extract(name, &missing)
                .unwrap_err()
                .to_string()
                .contains("missing"));
        }
    }
}
