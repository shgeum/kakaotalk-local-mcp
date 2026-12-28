//! PDF files: the text layer, or text recognition for scanned pages.

use super::{Extracted, ocr};

pub fn text(bytes: &[u8]) -> Extracted {
    // The library panics on some fonts it does not know. Those pages can still be recognized.
    let layer = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem_by_pages(bytes));
    let pages = match layer {
        Ok(Ok(pages)) => pages,
        _ => Vec::new(),
    };
    if readable(&pages) {
        return Ok(pages.join("\n"));
    }
    match ocr::pdf(bytes) {
        Ok(text) => Ok(text),
        Err(_) if pages.iter().any(|page| !page.trim().is_empty()) => Ok(pages.join("\n")),
        Err(error) => Err(error),
    }
}

/// Scans have no text layer, and a font without a character table gives symbols only.
fn readable(pages: &[String]) -> bool {
    let (mut good, mut bad) = (0, 0);
    for c in pages.iter().flat_map(|page| page.chars()) {
        match c {
            '\u{fffd}' | '\u{e000}'..='\u{f8ff}' | '\u{0}'..='\u{8}' => bad += 1,
            c if c.is_alphanumeric() => good += 1,
            _ => {}
        }
    }
    good >= 20 * pages.len().max(1) && bad * 10 < good
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One page that shows `line`, built by hand.
    fn file(line: &str) -> Vec<u8> {
        let content = format!("BT /F1 12 Tf 72 720 Td ({line}) Tj ET");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_owned(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_owned(),
        ];
        let mut out = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.push_str(&format!("{} 0 obj\n{object}\nendobj\n", index + 1));
        }
        let start = out.len();
        out.push_str("xref\n0 6\n0000000000 65535 f \n");
        for offset in offsets {
            out.push_str(&format!("{offset:010} 00000 n \n"));
        }
        out.push_str(&format!(
            "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
        ));
        out.into_bytes()
    }

    #[test]
    fn the_text_layer_is_used_when_there_is_one() {
        let line = "Please send the revised drawings by Friday";
        let text = super::super::text("a.pdf", &file(line)).unwrap();
        assert_eq!(text.trim(), line);
    }

    #[test]
    fn scans_and_unknown_fonts_are_not_taken_as_text() {
        assert!(!readable(&[]));
        assert!(!readable(&[String::new(), "3".into()]));
        assert!(!readable(&["\u{e001}".repeat(400)]));
        assert!(readable(&["읽을 수 있는 글입니다 ".repeat(5)]));
    }

    #[test]
    fn a_broken_file_is_an_error() {
        assert!(super::super::text("a.pdf", b"not a file").is_err());
    }
}
