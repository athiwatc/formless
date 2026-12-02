use anyhow::{anyhow, bail, Context, Result};
use std::io::{Cursor, Read};

const MAX_OFFICE_ENTRIES: usize = 256;
const MAX_OFFICE_XML_BYTES: u64 = 8 * 1024 * 1024;
const MAX_EXTRACTED_CHARS: usize = 1_000_000;
const MAX_EXTRACTED_BYTES: usize = MAX_EXTRACTED_CHARS * 4;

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
    let mut output = String::new();
    let mut cursor = 0;
    let mut word_text = false;
    let mut paragraph_depth = 0usize;
    let mut word_table_depth = 0usize;
    while cursor < xml.len() {
        let tag_start = xml[cursor..]
            .find('<')
            .map(|at| cursor + at)
            .unwrap_or(xml.len());
        if tag_start > cursor && capture_text(format, word_text, paragraph_depth) {
            append_limited(&mut output, &decode_entities(&xml[cursor..tag_start])?)?;
        }
        if tag_start == xml.len() {
            break;
        }
        if xml[tag_start..].starts_with("<!--") {
            let end = xml[tag_start + 4..]
                .find("-->")
                .map(|offset| tag_start + 4 + offset)
                .ok_or_else(|| anyhow!("Office document XML contains an unterminated comment"))?;
            cursor = end + 3;
            continue;
        }
        if xml[tag_start..].starts_with("<![CDATA[") {
            let content_start = tag_start + "<![CDATA[".len();
            let end = xml[content_start..]
                .find("]]>")
                .map(|offset| content_start + offset)
                .ok_or_else(|| {
                    anyhow!("Office document XML contains an unterminated CDATA section")
                })?;
            if capture_text(format, word_text, paragraph_depth) {
                append_limited(&mut output, &xml[content_start..end])?;
            }
            cursor = end + 3;
            continue;
        }
        let tag_end = tag_end(xml, tag_start)?;
        let raw_tag = &xml[tag_start + 1..tag_end];
        cursor = tag_end + 1;
        if raw_tag.starts_with('!') || raw_tag.starts_with('?') {
            continue;
        }
        let closing = raw_tag.starts_with('/');
        let self_closing = raw_tag.trim_end().ends_with('/');
        let name = raw_tag
            .trim_start_matches('/')
            .trim_start()
            .split(|ch: char| ch.is_whitespace() || ch == '/')
            .next()
            .unwrap_or_default();
        let local_name = name.rsplit(':').next().unwrap_or(name);
        match format {
            Format::Word => match (local_name, closing) {
                ("tbl", false) => word_table_depth += 1,
                ("tbl", true) => word_table_depth = word_table_depth.saturating_sub(1),
                ("t", false) => word_text = true,
                ("t", true) => word_text = false,
                ("p", true) if word_table_depth == 0 => separate_paragraph(&mut output),
                ("tc", true) => separate_cell(&mut output),
                ("tr", true) => separate_paragraph(&mut output),
                _ => {}
            },
            Format::OpenDocument => match (local_name, closing) {
                ("p" | "h", false) if !self_closing => paragraph_depth += 1,
                ("p" | "h", true) => {
                    paragraph_depth = paragraph_depth.saturating_sub(1);
                    separate_paragraph(&mut output);
                }
                ("s", false) if paragraph_depth > 0 => {
                    let count = attribute(raw_tag, "c")
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(1)
                        .clamp(1, 100);
                    append_limited(&mut output, &" ".repeat(count))?;
                }
                ("tab", false) if paragraph_depth > 0 => append_limited(&mut output, "\t")?,
                ("line-break", false) if paragraph_depth > 0 => append_limited(&mut output, "\n")?,
                _ => {}
            },
        }
        if self_closing && matches!(format, Format::Word) && local_name == "t" {
            word_text = false;
        }
    }
    Ok(output
        .trim_matches(|ch| matches!(ch, '\n' | '\t' | ' '))
        .to_string())
}

fn capture_text(format: Format, word_text: bool, paragraph_depth: usize) -> bool {
    match format {
        Format::Word => word_text,
        Format::OpenDocument => paragraph_depth > 0,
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
        decoded.push(ch);
        cursor = end + 1;
    }
    decoded.push_str(&text[cursor..]);
    Ok(decoded)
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
    if !output.is_empty() && !output.ends_with('\n') && !output.ends_with('\t') {
        output.push('\t');
    }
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

    #[test]
    fn docx_text_is_extracted_without_zip_bytes() {
        let bytes = package(
            "word/document.xml",
            r#"<w:document><w:body><w:p><w:r><w:t>Heading &amp; title</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>left</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>right</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#,
        );
        assert_eq!(
            extract("fixture.docx", &bytes).unwrap().as_deref(),
            Some("Heading & title\nleft\tright")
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
}
