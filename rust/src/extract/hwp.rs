//! HWP 5 files: compressed records inside an OLE container.

use std::io::{Cursor, Read};

use flate2::read::DeflateDecoder;

use super::{Extracted, Failure, MAX_PART_BYTES};

const PARAGRAPH_TEXT: u32 = 67;

pub fn text(bytes: &[u8]) -> Extracted {
    let mut file = cfb::CompoundFile::open(Cursor::new(bytes))?;
    let mut header = Vec::new();
    file.open_stream("/FileHeader")?.read_to_end(&mut header)?;
    if !header.starts_with(b"HWP Document File") || header.len() < 40 {
        return Err("not an HWP 5 file".into());
    }
    let flags = u32::from_le_bytes(header[36..40].try_into()?);
    if flags & 0b10 != 0 {
        return Err("the file is encrypted".into());
    }
    let mut out = String::new();
    for index in 0.. {
        let Ok(stream) = file.open_stream(format!("/BodyText/Section{index}")) else {
            break;
        };
        let section = if flags & 1 != 0 {
            bounded(DeflateDecoder::new(stream))?
        } else {
            bounded(stream)?
        };
        paragraphs(&section, &mut out);
    }
    Ok(out)
}

fn bounded(reader: impl Read) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    if reader.take(MAX_PART_BYTES + 1).read_to_end(&mut bytes)? as u64 > MAX_PART_BYTES {
        return Err("a part of the file is too large".into());
    }
    Ok(bytes)
}

/// Each record has a 32-bit header: tag (10 bits), level (10), size (12).
/// A size of 0xfff means that the real one follows.
fn paragraphs(mut data: &[u8], out: &mut String) {
    while let Some((head, rest)) = data.split_first_chunk::<4>() {
        let head = u32::from_le_bytes(*head);
        let (mut size, mut rest) = ((head >> 20) as usize, rest);
        if size == 0xfff {
            let Some((long, after)) = rest.split_first_chunk::<4>() else {
                return;
            };
            (size, rest) = (u32::from_le_bytes(*long) as usize, after);
        }
        let Some((body, after)) = rest.split_at_checked(size) else {
            return;
        };
        if head & 0x3ff == PARAGRAPH_TEXT {
            paragraph(body, out);
        }
        data = after;
    }
}

fn paragraph(body: &[u8], out: &mut String) {
    let (pairs, _) = body.as_chunks::<2>();
    let units = pairs
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect::<Vec<_>>();
    let mut kept = Vec::new();
    let mut at = 0;
    while let Some(&unit) = units.get(at) {
        at += 1;
        match unit {
            9 => {
                kept.push(9);
                at += 7;
            }
            10 | 13 => kept.push(10),
            24 | 30 | 31 => kept.push(32),
            0 | 25..=29 => {}
            // Tables, pictures, fields and the like take eight units in all.
            1..=23 => at += 7,
            _ => kept.push(unit),
        }
    }
    out.push_str(&String::from_utf16_lossy(&kept));
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::{Compression, write::DeflateEncoder};

    use super::*;

    fn record(tag: u32, body: &[u8]) -> Vec<u8> {
        let mut out = if body.len() < 0xfff {
            (tag | (body.len() as u32) << 20).to_le_bytes().to_vec()
        } else {
            let mut long = (tag | 0xfff << 20).to_le_bytes().to_vec();
            long.extend((body.len() as u32).to_le_bytes());
            long
        };
        out.extend(body);
        out
    }

    fn units(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    fn file(flags: u32, section: &[u8]) -> Vec<u8> {
        let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        let mut header = b"HWP Document File".to_vec();
        header.resize(36, 0);
        header.extend(flags.to_le_bytes());
        header.resize(256, 0);
        file.create_stream("/FileHeader")
            .unwrap()
            .write_all(&header)
            .unwrap();
        file.create_storage("/BodyText").unwrap();
        let mut packed = DeflateEncoder::new(Vec::new(), Compression::default());
        packed.write_all(section).unwrap();
        file.create_stream("/BodyText/Section0")
            .unwrap()
            .write_all(&if flags & 1 != 0 {
                packed.finish().unwrap()
            } else {
                section.to_vec()
            })
            .unwrap();
        file.into_inner().into_inner()
    }

    #[test]
    fn paragraphs_are_read_without_their_controls() {
        let mut first = units("공사 ");
        // A table: its code, 12 bytes of data, and the code again.
        first.extend([11, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 11, 0]);
        first.extend(units("일정\r"));
        let long = "가".repeat(3000);
        let mut section = record(66, &[0; 22]);
        section.extend(record(PARAGRAPH_TEXT, &first));
        section.extend(record(PARAGRAPH_TEXT, &units(&long)));
        for flags in [0, 1] {
            let text = super::super::text("공문.hwp", &file(flags, &section)).unwrap();
            assert_eq!(text, format!("공사 일정\n\n{long}"));
        }
    }

    #[test]
    fn an_encrypted_file_is_an_error() {
        let file = file(0b11, &record(PARAGRAPH_TEXT, &units("비밀")));
        assert!(super::super::text("공문.hwp", &file).is_err());
    }
}
