//! Text recognition with the engine that comes with Windows. Nothing leaves the computer.

#[cfg(not(windows))]
use super::Extracted;

#[cfg(not(windows))]
pub fn available() -> bool {
    false
}

#[cfg(not(windows))]
pub fn image(_: &[u8]) -> Extracted {
    Err("text recognition needs Windows".into())
}

#[cfg(not(windows))]
pub fn pdf(_: &[u8]) -> Extracted {
    Err("text recognition needs Windows".into())
}

#[cfg(windows)]
pub use native::{available, image, pdf};

#[cfg(windows)]
mod native {
    use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
    use windows::Globalization::Language;
    use windows::Graphics::Imaging::{
        BitmapAlphaMode, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat,
        BitmapTransform, ColorManagementMode, ExifOrientationMode,
    };
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};
    use windows::core::h;

    use super::super::{Extracted, Failure};

    /// A scanned document is read this far.
    const MAX_PAGES: u32 = 30;
    /// Small letters are recognized better when an image is enlarged to about this width.
    const GOOD_WIDTH: u32 = 2000;

    fn stream(bytes: &[u8]) -> Result<InMemoryRandomAccessStream, Failure> {
        let stream = InMemoryRandomAccessStream::new()?;
        let writer = DataWriter::CreateDataWriter(&stream)?;
        writer.WriteBytes(bytes)?;
        writer.StoreAsync()?.join()?;
        writer.DetachStream()?;
        stream.Seek(0)?;
        Ok(stream)
    }

    fn engine() -> Result<OcrEngine, Failure> {
        let korean = Language::CreateLanguage(h!("ko"))?;
        if !OcrEngine::IsLanguageSupported(&korean)? {
            return Err("Korean text recognition is not installed in Windows".into());
        }
        Ok(OcrEngine::TryCreateFromLanguage(&korean)?)
    }

    fn recognize(engine: &OcrEngine, stream: &InMemoryRandomAccessStream) -> Extracted {
        let decoder = BitmapDecoder::CreateAsync(stream)?.join()?;
        let (width, height) = (decoder.PixelWidth()?, decoder.PixelHeight()?);
        let longest = f64::from(width.max(height).max(1));
        let largest = f64::from(OcrEngine::MaxImageDimension()?);
        let scale = (f64::from(GOOD_WIDTH) / f64::from(width.max(1)))
            .clamp(1.0, 3.0)
            .min(largest / longest);
        let transform = BitmapTransform::new()?;
        transform.SetScaledWidth((f64::from(width) * scale) as u32)?;
        transform.SetScaledHeight((f64::from(height) * scale) as u32)?;
        transform.SetInterpolationMode(BitmapInterpolationMode::Fant)?;
        let bitmap = decoder
            .GetSoftwareBitmapTransformedAsync(
                BitmapPixelFormat::Bgra8,
                BitmapAlphaMode::Premultiplied,
                &transform,
                ExifOrientationMode::RespectExifOrientation,
                ColorManagementMode::DoNotColorManage,
            )?
            .join()?;
        let mut out = String::new();
        for line in engine.RecognizeAsync(&bitmap)?.join()?.Lines()? {
            out.push_str(&line.Text()?.to_string_lossy());
            out.push('\n');
        }
        Ok(out)
    }

    pub fn available() -> bool {
        engine().is_ok()
    }

    pub fn image(bytes: &[u8]) -> Extracted {
        recognize(&engine()?, &stream(bytes)?)
    }

    pub fn pdf(bytes: &[u8]) -> Extracted {
        let engine = engine()?;
        let document = PdfDocument::LoadFromStreamAsync(&stream(bytes)?)?.join()?;
        let count = document.PageCount()?;
        let mut out = String::new();
        for index in 0..count.min(MAX_PAGES) {
            let options = PdfPageRenderOptions::new()?;
            options.SetDestinationWidth(GOOD_WIDTH)?;
            let page = InMemoryRandomAccessStream::new()?;
            document
                .GetPage(index)?
                .RenderWithOptionsToStreamAsync(&page, &options)?
                .join()?;
            page.Seek(0)?;
            out.push_str(&recognize(&engine, &page)?);
            out.push('\n');
        }
        if count > MAX_PAGES {
            out.push_str(&format!("(전체 {count}쪽 중 {MAX_PAGES}쪽까지)\n"));
        }
        Ok(out)
    }
}
