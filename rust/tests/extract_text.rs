//! The helper process, started the way the watcher starts it. The pictures are synthetic.

use std::path::Path;

use hermes_kakao_mcp::attachments::read_in_helper;
use hermes_kakao_mcp::errors::Result;
use hermes_kakao_mcp::extract::photo_text_available;
use hermes_kakao_mcp::watcher::Stop;

fn read(name: &str, bytes: &[u8]) -> Result<String> {
    let program = Path::new(env!("CARGO_BIN_EXE_hermes-kakao-mcp"));
    read_in_helper(program, name, bytes, &Stop::default())
}

fn joined(text: &str) -> String {
    text.split_whitespace().collect()
}

/// A page that holds only a picture, as a scanner makes it.
fn scan(jpeg: &[u8]) -> Vec<u8> {
    let content = "q 540 0 0 156 36 600 cm /Im0 Do Q";
    let objects: [(String, Option<&[u8]>); 5] = [
        ("<< /Type /Catalog /Pages 2 0 R >>".into(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /XObject << /Im0 5 0 R >> >> >>".into(),
            None,
        ),
        (format!("<< /Length {} >>", content.len()), Some(content.as_bytes())),
        (
            format!("<< /Type /XObject /Subtype /Image /Width 900 /Height 260 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>", jpeg.len()),
            Some(jpeg),
        ),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, (dictionary, stream)) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{dictionary}\n", index + 1).bytes());
        if let Some(stream) = stream {
            out.extend(b"stream\n");
            out.extend(*stream);
            out.extend(b"\nendstream\n");
        }
        out.extend(b"endobj\n");
    }
    let start = out.len();
    out.extend(b"xref\n0 6\n0000000000 65535 f \n");
    for offset in offsets {
        out.extend(format!("{offset:010} 00000 n \n").bytes());
    }
    out.extend(format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n").bytes());
    out
}

#[test]
fn documents_are_read_and_a_broken_one_is_an_error() {
    assert_eq!(
        read("메모.txt", "첫 줄\r\n둘째 줄".as_bytes()).unwrap(),
        "첫 줄\n둘째 줄"
    );
    // More than a pipe holds, in both directions.
    let long = "가나다라 ".repeat(15_000);
    assert_eq!(read("긴 글.txt", long.as_bytes()).unwrap(), long.trim_end());
    assert!(read("깨진.docx", b"not a file").is_err());
    assert!(read("모르는.xyz", b"?").is_err());
}

#[test]
fn korean_in_photos_and_scans_is_recognized() {
    if !photo_text_available() {
        eprintln!("skipped: Windows has no Korean text recognition here");
        return;
    }
    let photo = read("photo.jpg", include_bytes!("fixtures/korean.png")).unwrap();
    let scanned = read("스캔.pdf", &scan(include_bytes!("fixtures/korean.jpg"))).unwrap();
    for text in [photo, scanned] {
        let text = joined(&text);
        assert!(
            text.contains("도면을보내주세요") && text.contains("3200"),
            "{text}"
        );
    }
}
