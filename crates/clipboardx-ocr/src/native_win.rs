use clipboardx_model::{OcrError, OcrOutput, OcrProvider};
use windows::Graphics::Imaging::BitmapDecoder;
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};

/// Native Windows 10/11 OCR engine backed by safe WinRT `Windows.Media.Ocr`.
#[derive(Debug, Default)]
pub struct WindowsNativeOcrProvider;

impl WindowsNativeOcrProvider {
    pub const fn new() -> Self {
        Self
    }
}

impl OcrProvider for WindowsNativeOcrProvider {
    fn id(&self) -> &str {
        "native.windows.winrt"
    }

    fn display_name(&self) -> &str {
        "Windows WinRT OCR"
    }

    fn is_available(&self) -> bool {
        OcrEngine::TryCreateFromUserProfileLanguages().is_ok()
    }

    fn recognize_png(
        &self,
        png_bytes: &[u8],
        _lang_hint: Option<&str>,
    ) -> Result<OcrOutput, OcrError> {
        if png_bytes.is_empty() {
            return Err(OcrError::Inference("empty image buffer".to_owned()));
        }

        let stream = InMemoryRandomAccessStream::new().map_err(|err| {
            OcrError::Inference(format!("create WinRT memory stream failed: {err}"))
        })?;
        let writer = DataWriter::CreateDataWriter(&stream)
            .map_err(|err| OcrError::Inference(format!("create DataWriter failed: {err}")))?;
        writer
            .WriteBytes(png_bytes)
            .map_err(|err| OcrError::Inference(format!("write image bytes failed: {err}")))?;
        writer
            .StoreAsync()
            .map_err(|err| OcrError::Inference(format!("store WinRT buffer failed: {err}")))?
            .join()
            .map_err(|err| OcrError::Inference(format!("await store buffer failed: {err}")))?;
        let _ = writer.DetachStream();
        stream
            .Seek(0)
            .map_err(|err| OcrError::Inference(format!("seek stream failed: {err}")))?;

        let decoder = BitmapDecoder::CreateAsync(&stream)
            .map_err(|err| OcrError::Inference(format!("create BitmapDecoder failed: {err}")))?
            .join()
            .map_err(|err| OcrError::Inference(format!("await BitmapDecoder failed: {err}")))?;

        let bitmap = decoder
            .GetSoftwareBitmapAsync()
            .map_err(|err| OcrError::Inference(format!("decode SoftwareBitmap failed: {err}")))?
            .join()
            .map_err(|err| OcrError::Inference(format!("await SoftwareBitmap failed: {err}")))?;

        let engine = OcrEngine::TryCreateFromUserProfileLanguages()
            .map_err(|err| OcrError::Unavailable(format!("init WinRT OcrEngine failed: {err}")))?;

        let result = engine
            .RecognizeAsync(&bitmap)
            .map_err(|err| OcrError::Inference(format!("start RecognizeAsync failed: {err}")))?
            .join()
            .map_err(|err| OcrError::Inference(format!("await RecognizeAsync failed: {err}")))?;

        let text = extract_structured_ocr_lines(&result)?;

        Ok(OcrOutput {
            full_text: text,
            provider_id: self.id().to_owned(),
        })
    }
}

fn extract_structured_ocr_lines(
    result: &windows::Media::Ocr::OcrResult,
) -> Result<String, OcrError> {
    let Ok(lines) = result.Lines() else {
        let fallback = result
            .Text()
            .map_err(|err| OcrError::Inference(format!("extract OCR text failed: {err}")))?;
        return Ok(fallback.to_string_lossy().trim().to_owned());
    };

    let count = lines.Size().unwrap_or(0);
    let mut formatted_lines = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let Ok(line) = lines.GetAt(idx) else {
            continue;
        };
        let line_str = if let Ok(words) = line.Words() {
            let wcount = words.Size().unwrap_or(0);
            let mut tokens = Vec::with_capacity(wcount as usize);
            for widx in 0..wcount {
                if let Ok(word) = words.GetAt(widx)
                    && let Ok(t) = word.Text()
                {
                    let s = t.to_string_lossy();
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        tokens.push(trimmed.to_owned());
                    }
                }
            }
            join_ocr_words(&tokens)
        } else if let Ok(t) = line.Text() {
            t.to_string_lossy().trim().to_owned()
        } else {
            String::new()
        };
        if !line_str.is_empty() {
            formatted_lines.push(line_str);
        }
    }

    Ok(formatted_lines.join("\n"))
}

fn is_cjk_or_fullwidth(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xFF00..=0xFFEF
    )
}

/// Joins WinRT OCR word tokens without injecting spurious spaces between adjacent CJK characters,
/// while preserving standard spaces between Latin/ASCII words and numbers.
fn join_ocr_words(words: &[String]) -> String {
    let mut out = String::new();
    let mut prev_last: Option<char> = None;
    for word in words {
        let Some(first) = word.chars().next() else {
            continue;
        };
        if let Some(prev) = prev_last
            && !(is_cjk_or_fullwidth(prev) && is_cjk_or_fullwidth(first))
        {
            out.push(' ');
        }
        out.push_str(word);
        prev_last = word.chars().last();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winrt_ocr_provider_initializes_without_panic_on_windows() {
        let provider = WindowsNativeOcrProvider::new();
        assert_eq!(provider.id(), "native.windows.winrt");
        let _available = provider.is_available();
    }

    #[test]
    fn joins_cjk_words_tightly_while_keeping_latin_spaces() {
        let cjk = vec![
            "跨".to_owned(),
            "平".to_owned(),
            "台".to_owned(),
            "Rust".to_owned(),
            "剪".to_owned(),
            "贴".to_owned(),
            "板".to_owned(),
        ];
        assert_eq!(join_ocr_words(&cjk), "跨平台 Rust 剪贴板");

        let code = vec![
            "pub".to_owned(),
            "fn".to_owned(),
            "main()".to_owned(),
            "{".to_owned(),
        ];
        assert_eq!(join_ocr_words(&code), "pub fn main() {");
    }
}
