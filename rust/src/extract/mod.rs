//! Text inside a photo or document, for the `extract-text` helper process.
//!
//! The input comes from other people, so it is only read in a process of its own that the
//! watcher can lose: a parser that panics or hangs costs one attachment and nothing else.

mod hwp;
mod ocr;
mod office;
mod pdf;

use encoding_rs::{EUC_KR, UTF_8, UTF_16BE, UTF_16LE};

/// Longer text is cut here.
pub const MAX_CHARS: usize = 100_000;
/// What one compressed part may unpack to.
const MAX_PART_BYTES: u64 = 50 * 1024 * 1024;

/// Whether Windows has its Korean text recognition, which photos and scans need.
pub use ocr::available as photo_text_available;

type Failure = Box<dyn std::error::Error + Send + Sync>;
type Extracted = Result<String, Failure>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Image,
    Pdf,
    Word,
    Slides,
    Sheet,
    Hwpx,
    Hwp,
    Plain,
}

fn format(name: &str) -> Option<Format> {
    let extension = name.rsplit_once('.')?.1.to_lowercase();
    Some(match extension.as_str() {
        "jpg" | "jpeg" | "png" | "bmp" | "gif" | "webp" | "tif" | "tiff" | "heic" => Format::Image,
        "pdf" => Format::Pdf,
        "docx" => Format::Word,
        "pptx" => Format::Slides,
        "xlsx" | "xlsm" | "xls" => Format::Sheet,
        "hwpx" => Format::Hwpx,
        "hwp" => Format::Hwp,
        "txt" | "md" | "csv" => Format::Plain,
        _ => return None,
    })
}

/// Whether a file with this name can hold text that this module finds.
pub fn supported(name: &str) -> bool {
    format(name).is_some()
}

/// The text in the file, tidied and at most `MAX_CHARS` long. Empty when it holds none.
pub fn text(name: &str, bytes: &[u8]) -> Extracted {
    let raw = match format(name).ok_or("unsupported")? {
        Format::Image => ocr::image(bytes)?,
        Format::Pdf => pdf::text(bytes)?,
        Format::Word => office::word(bytes)?,
        Format::Slides => office::slides(bytes)?,
        Format::Sheet => office::sheet(bytes)?,
        Format::Hwpx => office::hwpx(bytes)?,
        Format::Hwp => hwp::text(bytes)?,
        Format::Plain => plain(bytes),
    };
    Ok(tidy(&raw))
}

fn plain(bytes: &[u8]) -> String {
    let encoding = if bytes.starts_with(&[0xff, 0xfe]) {
        UTF_16LE
    } else if bytes.starts_with(&[0xfe, 0xff]) {
        UTF_16BE
    } else if std::str::from_utf8(bytes).is_ok() {
        UTF_8
    } else {
        EUC_KR
    };
    encoding.decode(bytes).0.into_owned()
}

/// No control characters, no trailing spaces and never more than one empty line in a row.
fn tidy(raw: &str) -> String {
    let mut out = String::new();
    let mut empty = 0;
    for line in raw.lines() {
        let line = line
            .chars()
            .filter(|c| *c == '\t' || !c.is_control())
            .collect::<String>();
        let line = line.trim_end();
        empty = if line.trim().is_empty() { empty + 1 } else { 0 };
        if empty > 1 || (empty == 1 && out.is_empty()) {
            continue;
        }
        out.push_str(if empty == 1 { "" } else { line });
        out.push('\n');
    }
    let out = out.trim_end();
    match out.char_indices().nth(MAX_CHARS) {
        Some((at, _)) => format!("{}\n(뒷부분 생략)", &out[..at]),
        None => out.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_file_types_are_read() {
        for name in ["견적서.PDF", "a.b.docx", "사진.jpg", "표.xls", "공문.hwp"] {
            assert!(supported(name), "{name}");
        }
        for name in [
            "시안.psd",
            "자료.zip",
            "이름만",
            "설치.exe",
            "매크로.docm.scr",
        ] {
            assert!(!supported(name), "{name}");
        }
        assert!(text("자료.zip", b"").is_err());
    }

    #[test]
    fn plain_text_is_read_in_the_usual_korean_encodings() {
        let korean = "내일까지 부탁드립니다";
        assert_eq!(text("a.txt", korean.as_bytes()).unwrap(), korean);
        assert_eq!(text("a.txt", &EUC_KR.encode(korean).0).unwrap(), korean);
        let mut utf16 = vec![0xff, 0xfe];
        utf16.extend(korean.encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(text("a.txt", &utf16).unwrap(), korean);
    }

    #[test]
    fn text_is_tidied_and_bounded() {
        assert_eq!(tidy("\n\n 가 \u{0}\r\n\n\n\n나\t다\n\n"), " 가\n\n나\t다");
        let long = tidy(&"가".repeat(MAX_CHARS + 1));
        assert!(long.ends_with("가\n(뒷부분 생략)"));
        assert_eq!(long.matches('가').count(), MAX_CHARS);
    }
}
