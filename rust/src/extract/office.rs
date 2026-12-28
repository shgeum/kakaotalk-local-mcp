//! Word, PowerPoint, Excel and HWPX files.

use std::io::{Cursor, Read};

use calamine::{Data, Reader, Xls, Xlsx};
use quick_xml::events::Event;

use super::{Extracted, Failure, MAX_PART_BYTES};

type Archive<'a> = zip::ZipArchive<Cursor<&'a [u8]>>;

fn part(archive: &mut Archive, name: &str) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    let read = archive
        .by_name(name)?
        .take(MAX_PART_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if read as u64 > MAX_PART_BYTES {
        return Err("a part of the file is too large".into());
    }
    Ok(bytes)
}

/// Parts named `<prefix><number>.xml`, by number.
fn numbered(archive: &Archive, prefix: &str) -> Vec<String> {
    let mut found = archive
        .file_names()
        .filter_map(|name| {
            let name = name.ok()?.into_owned();
            let number = name.strip_prefix(prefix)?.strip_suffix(".xml")?;
            Some((number.parse::<u32>().ok()?, name))
        })
        .collect::<Vec<_>>();
    found.sort();
    found.into_iter().map(|(_, name)| name).collect()
}

/// The content of every `t` element, a line for each `p` and a tab after each table cell `tc`.
/// Word, PowerPoint and HWPX all use these names, in different namespaces.
fn xml_text(xml: &[u8]) -> Extracted {
    let mut reader = quick_xml::Reader::from_reader(xml);
    reader.config_mut().check_end_names = false;
    let mut out = String::new();
    let mut in_text = 0usize;
    let mut buffer = Vec::new();
    loop {
        match reader.read_event_into(&mut buffer)? {
            Event::Start(tag) => match tag.local_name().as_ref() {
                "t" => in_text += 1,
                "tab" | "tc" => out.push('\t'),
                _ => {}
            },
            Event::Empty(tag) => match tag.local_name().as_ref() {
                "tab" => out.push('\t'),
                "br" | "lineBreak" => out.push('\n'),
                _ => {}
            },
            Event::End(tag) => match tag.local_name().as_ref() {
                "t" => in_text = in_text.saturating_sub(1),
                "p" => out.push('\n'),
                _ => {}
            },
            Event::Text(text) if in_text > 0 => out.push_str(&text.xml10_content()),
            Event::CData(text) if in_text > 0 => out.push_str(&text.xml10_content()),
            Event::GeneralRef(name) if in_text > 0 => {
                if let Some(c) = name.resolve_char_ref()? {
                    out.push(c);
                } else {
                    let name = name.into_inner();
                    out.push_str(quick_xml::escape::resolve_xml_entity(&name).unwrap_or(""));
                }
            }
            Event::Eof => return Ok(out),
            _ => {}
        }
        buffer.clear();
    }
}

pub fn word(bytes: &[u8]) -> Extracted {
    let mut archive = Archive::new(Cursor::new(bytes))?;
    let mut out = xml_text(&part(&mut archive, "word/document.xml")?)?;
    // Change requests are often written as comments.
    for (name, title) in [
        ("word/comments.xml", "메모"),
        ("word/footnotes.xml", "각주"),
    ] {
        if archive.index_for_name(name).is_some() {
            let text = xml_text(&part(&mut archive, name)?)?;
            if !text.trim().is_empty() {
                out.push_str(&format!("\n[{title}]\n{text}"));
            }
        }
    }
    Ok(out)
}

pub fn slides(bytes: &[u8]) -> Extracted {
    let mut archive = Archive::new(Cursor::new(bytes))?;
    let mut out = String::new();
    for (index, name) in numbered(&archive, "ppt/slides/slide").iter().enumerate() {
        let text = xml_text(&part(&mut archive, name)?)?;
        out.push_str(&format!("[슬라이드 {}]\n{text}\n", index + 1));
    }
    for name in numbered(&archive, "ppt/notesSlides/notesSlide") {
        out.push_str(&format!(
            "[발표자 노트]\n{}\n",
            xml_text(&part(&mut archive, &name)?)?
        ));
    }
    Ok(out)
}

pub fn hwpx(bytes: &[u8]) -> Extracted {
    let mut archive = Archive::new(Cursor::new(bytes))?;
    let sections = numbered(&archive, "Contents/section");
    if sections.is_empty() {
        return Err("no sections, or the file is encrypted".into());
    }
    let mut out = String::new();
    for name in sections {
        out.push_str(&xml_text(&part(&mut archive, &name)?)?);
    }
    Ok(out)
}

/// Goes by the content, because an `.xls` name is often given to the newer format.
pub fn sheet(bytes: &[u8]) -> Extracted {
    if bytes.starts_with(b"PK") {
        rows(Xlsx::new(Cursor::new(bytes))?)
    } else {
        rows(Xls::new(Cursor::new(bytes))?)
    }
}

fn rows<'a, R: Reader<Cursor<&'a [u8]>>>(mut book: R) -> Extracted {
    let mut out = String::new();
    for name in book.sheet_names() {
        let Ok(range) = book.worksheet_range(&name) else {
            continue;
        };
        let rows = range
            .rows()
            .map(|row| {
                let cells = row.iter().map(cell).collect::<Vec<_>>().join("\t");
                cells.trim_end().to_owned()
            })
            .filter(|row| !row.is_empty())
            .collect::<Vec<_>>();
        if !rows.is_empty() {
            out.push_str(&format!("[시트 {name}]\n{}\n\n", rows.join("\n")));
        }
        if out.len() > super::MAX_CHARS * 4 {
            break;
        }
    }
    Ok(out)
}

fn cell(value: &Data) -> String {
    match value {
        Data::DateTime(date) => date
            .to_ymd_hms_milli()
            .into_date_text()
            .unwrap_or_else(|| value.to_string()),
        Data::String(text) => text.replace(['\r', '\n'], " "),
        Data::Error(_) => String::new(),
        _ => value.to_string(),
    }
}

trait IntoDateText {
    fn into_date_text(self) -> Option<String>;
}

impl IntoDateText for (u16, u8, u8, u8, u8, u8, u16) {
    fn into_date_text(self) -> Option<String> {
        let (year, month, day, hour, minute, ..) = self;
        Some(match (year >= 1900, hour, minute) {
            (true, 0, 0) => format!("{year}-{month:02}-{day:02}"),
            (true, ..) => format!("{year}-{month:02}-{day:02} {hour:02}:{minute:02}"),
            (false, ..) => return None,
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::io::Write;

    use super::*;

    pub fn zipped(parts: &[(&str, &str)]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in parts {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(content.as_bytes()).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn word_text_tables_and_comments() {
        let file = zipped(&[
            (
                "word/document.xml",
                r#"<w:document xmlns:w="w"><w:p><w:r><w:t>도면 1을 </w:t></w:r><w:r><w:t>수정 &amp; 회신 &#40;급함&#41;</w:t></w:r></w:p>
                <w:tbl><w:tr><w:tc><w:p><w:t>항목</w:t></w:p></w:tc><w:tc><w:p><w:t>값</w:t></w:p></w:tc></w:tr></w:tbl>
                <w:p><w:instrText>PAGE</w:instrText></w:p></w:document>"#,
            ),
            (
                "word/comments.xml",
                r#"<w:comments xmlns:w="w"><w:comment><w:p><w:t>여기 색을 바꿔 주세요</w:t></w:p></w:comment></w:comments>"#,
            ),
        ]);
        let text = super::super::text("요청.docx", &file).unwrap();
        assert!(text.starts_with("도면 1을 수정 & 회신 (급함)\n"), "{text}");
        assert!(text.contains("항목\n") && text.contains("값\n"), "{text}");
        assert!(
            text.ends_with("[메모]\n여기 색을 바꿔 주세요") && !text.contains("PAGE"),
            "{text}"
        );
    }

    #[test]
    fn slides_come_in_order_with_notes() {
        let slide = |t: &str| {
            format!(
                r#"<p:sld xmlns:p="p" xmlns:a="a"><a:p><a:r><a:t>{t}</a:t></a:r></a:p></p:sld>"#
            )
        };
        let file = zipped(&[
            ("ppt/slides/slide10.xml", &slide("열 번째")),
            ("ppt/slides/slide2.xml", &slide("두 번째")),
            ("ppt/slides/_rels/slide2.xml.rels", "<x/>"),
            ("ppt/notesSlides/notesSlide1.xml", &slide("말할 내용")),
        ]);
        let text = super::super::text("발표.pptx", &file).unwrap();
        assert_eq!(
            text,
            "[슬라이드 1]\n두 번째\n\n[슬라이드 2]\n열 번째\n\n[발표자 노트]\n말할 내용"
        );
    }

    #[test]
    fn hwpx_sections_are_joined() {
        let section = |t: &str| {
            format!(
                r#"<hs:sec xmlns:hs="s" xmlns:hp="p"><hp:p><hp:run><hp:t>{t}</hp:t></hp:run></hp:p></hs:sec>"#
            )
        };
        let file = zipped(&[
            ("Contents/section1.xml", &section("뒤")),
            ("Contents/section0.xml", &section("앞")),
        ]);
        assert_eq!(super::super::text("공문.hwpx", &file).unwrap(), "앞\n뒤");
        assert!(super::super::text("공문.hwpx", &zipped(&[("mimetype", "x")])).is_err());
    }

    #[test]
    fn sheet_rows_keep_their_columns() {
        let file = zipped(&[
            (
                "[Content_Types].xml",
                r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>"#,
            ),
            (
                "_rels/.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="견적" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>품목</t></is></c><c r="C1"><v>1500</v></c></row><row r="3"><c r="A3" t="inlineStr"><is><t>합계</t></is></c></row></sheetData></worksheet>"#,
            ),
        ]);
        assert_eq!(
            super::super::text("견적.xlsx", &file).unwrap(),
            "[시트 견적]\n품목\t\t1500\n합계"
        );
    }

    #[test]
    fn a_broken_file_is_an_error() {
        for name in ["a.docx", "a.pptx", "a.xlsx", "a.hwpx", "a.hwp", "a.xls"] {
            assert!(super::super::text(name, b"not a file").is_err(), "{name}");
        }
    }
}
