//! PDF text extraction and page rendering shared by read tools.

use std::fmt::Write as _;

mod fixture;
mod process;
mod worker;
pub use fixture::make_test_pdf;
use worker::Operation;
#[doc(hidden)]
pub use worker::dispatch_pdf_read;

use crate::types::output::{FileContent, ReadFileOutput};

use super::metadata::{bytes_to_metadata, is_pdf_magic};

pub const MAX_PDF_BYTES: usize = 50 * 1024 * 1024;
const PDF_AUTO_READ_THRESHOLD: usize = 10;
const PDF_RENDER_DPI: u32 = 150;
const PDF_RENDER_JPEG_QUALITY: u8 = 85;
/// Larger pages are drawn at a lower resolution. A4 and Letter at 150 dpi are about 2.2 megapixels.
const PDF_RENDER_MAX_PIXELS: u64 = 4_000_000;
pub const PDF_PROCESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Maximum pages per read_file call when using explicit `pages` param.
pub const PDF_MAX_PAGES_PER_READ: usize = 20;

/// Shared async wrapper for in-process document extraction.
pub async fn run_document_extraction<F>(
    file_bytes: Vec<u8>,
    path: &std::path::Path,
    format_label: &str,
    max_bytes: usize,
    timeout: std::time::Duration,
    extract_fn: F,
) -> Result<ReadFileOutput, fuigo_tool_runtime::ToolError>
where
    F: FnOnce(Vec<u8>) -> Result<ReadFileOutput, String> + Send + 'static,
{
    if file_bytes.len() > max_bytes {
        return Ok(ReadFileOutput::FileReadError(format!(
            "{format_label} file is {:.1} MB, exceeds the {:.0} MB limit.",
            file_bytes.len() as f64 / 1_048_576.0,
            max_bytes as f64 / 1_048_576.0,
        )));
    }

    tracing::info!(
        size_bytes = file_bytes.len(),
        format_label,
        "processing document"
    );

    let result = tokio::time::timeout(
        timeout,
        tokio::task::spawn_blocking(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| extract_fn(file_bytes)))
        }),
    )
    .await;

    match result {
        Ok(Ok(Ok(Ok(mut output)))) => {
            if let ReadFileOutput::FileContent(ref mut fc) = output {
                fc.absolute_path = path.to_path_buf();
            }
            Ok(output)
        }
        Err(_elapsed) => Ok(ReadFileOutput::FileReadError(format!(
            "{format_label} processing timed out after {}s: {}. Reading it the same way again will time out again.{}",
            timeout.as_secs(),
            path.display(),
            if format_label == "PDF" {
                " Use format='text', or ask for fewer pages."
            } else {
                ""
            }
        ))),
        Ok(Ok(Ok(Err(e)))) => Ok(ReadFileOutput::FileReadError(e)),
        Ok(Ok(Err(_panic))) => Ok(ReadFileOutput::FileReadError(format!(
            "{format_label} processing failed (internal error): {}",
            path.display()
        ))),
        Ok(Err(e)) => Ok(ReadFileOutput::FileReadError(format!(
            "{format_label} processing failed: {}",
            e
        ))),
    }
}

pub(crate) async fn handle_pdf(
    file_bytes: Vec<u8>,
    path: &std::path::Path,
    pages: Option<String>,
    format: Option<&str>,
) -> Result<ReadFileOutput, fuigo_tool_runtime::ToolError> {
    let op = match format {
        None | Some("image") => Operation::Images(pages),
        Some("text") => Operation::Text(pages),
        Some(other) => {
            return Ok(ReadFileOutput::FileReadError(format!(
                "Invalid format '{}'. Supported values: 'image' (default), 'text'.",
                other
            )));
        }
    };

    let mut output = process::read(file_bytes, op)
        .await
        .unwrap_or_else(ReadFileOutput::FileReadError);
    if let ReadFileOutput::FileContent(fc) = &mut output {
        fc.absolute_path = path.to_path_buf();
    }
    Ok(output)
}

/// Parse a page range specification into sorted, deduplicated 0-based page indices.
pub fn parse_page_range(spec: &str, page_count: usize) -> Result<Vec<usize>, String> {
    let mut pages = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start, end)) = part.split_once('-') {
            let start: usize = start
                .trim()
                .parse()
                .map_err(|_| format!("invalid page number: '{}'", start.trim()))?;
            let end = if end.trim().is_empty() {
                page_count
            } else {
                end.trim()
                    .parse()
                    .map_err(|_| format!("invalid page number: '{}'", end.trim()))?
            };
            if start < 1 || start > page_count {
                return Err(format!(
                    "page {} out of range (document has {} pages)",
                    start, page_count
                ));
            }
            if start > end {
                return Err(format!(
                    "invalid page range: {}-{} (start must be ≤ end)",
                    start, end
                ));
            }
            let end = end.min(page_count);
            // Bound expansion even when validating a page count supplied by the child.
            if end - start >= PDF_MAX_PAGES_PER_READ {
                return Err(format!(
                    "requested {} pages, maximum is {} per call",
                    end - start + 1,
                    PDF_MAX_PAGES_PER_READ
                ));
            }
            for p in start..=end {
                pages.push(p - 1);
            }
        } else {
            let p: usize = part
                .parse()
                .map_err(|_| format!("invalid page number: '{}'", part))?;
            if p < 1 || p > page_count {
                return Err(format!(
                    "page {} out of range (document has {} pages)",
                    p, page_count
                ));
            }
            pages.push(p - 1);
        }
    }
    pages.sort_unstable();
    pages.dedup();
    if pages.len() > PDF_MAX_PAGES_PER_READ {
        return Err(format!(
            "requested {} pages, maximum is {} per call",
            pages.len(),
            PDF_MAX_PAGES_PER_READ
        ));
    }
    if pages.is_empty() {
        return Err("no pages specified".to_string());
    }
    Ok(pages)
}

pub fn raw_text_to_file_content(text: String) -> ReadFileOutput {
    let total_lines = text.matches('\n').count() + 1;
    let mut content = String::new();
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            content.push('\n');
        }
        write!(&mut content, "{}\u{2192}{line}", i + 1).ok();
    }

    ReadFileOutput::FileContent(FileContent {
        content,
        content_concise: None,
        absolute_path: std::path::PathBuf::new(),
        offset: None,
        limit: None,
        raw_output: text,
        total_lines,
        extracted_images: Vec::new(),
    })
}

/// Plain text from all PDF pages in the `Read` format.
pub fn extract_pdf_plain_text_cursor(bytes: Vec<u8>) -> Result<String, String> {
    // A caller may already be inside a runtime, including a single-threaded one.
    std::thread::Builder::new()
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?
                .block_on(pdf_cursor_text(bytes))
        })
        .map_err(|e| format!("Could not start the PDF helper: {e}"))?
        .join()
        .map_err(|_| "PDF helper failed".to_owned())?
}

pub(crate) async fn pdf_cursor_text(bytes: Vec<u8>) -> Result<String, String> {
    match process::read(bytes, Operation::All).await? {
        ReadFileOutput::FileContent(fc) => Ok(fc.raw_output),
        _ => Err("Invalid PDF text reply".into()),
    }
}

/// Three-tier PDF detection: infer metadata, magic bytes, or extension.
pub fn is_pdf_file(file_bytes: &[u8], extension: &str) -> bool {
    bytes_to_metadata(file_bytes).is_ok_and(|m| m.is_pdf())
        || is_pdf_magic(file_bytes)
        || extension == "pdf"
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::worker::{
        draw_pages, extract_pdf_plain_text_all, extract_pdf_text, render_pdf_pages,
    };
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose;

    #[test]
    fn extract_pdf_plain_text_all_reads_every_page() {
        let pdf_bytes = make_test_pdf(&["Alpha", "Beta"]);
        let text = extract_pdf_plain_text_all(pdf_bytes).unwrap();
        assert!(text.contains("--- Page 1 ---"));
        assert!(text.contains("--- Page 2 ---"));
        assert!(text.contains("Alpha"));
        assert!(text.contains("Beta"));
    }

    #[test]
    fn extract_pdf_plain_text_cursor_uses_page_of_markers() {
        let pdf_bytes = make_test_pdf(&["Alpha", "Beta"]);
        let text = extract_pdf_plain_text_cursor(pdf_bytes).unwrap();
        assert!(text.contains("Alpha"));
        assert!(text.contains("Beta"));
        assert!(text.contains("-- 1 of 2 --"));
        assert!(text.contains("-- 2 of 2 --"));
        assert!(!text.contains("--- Page"));
    }

    #[test]
    fn extract_pdf_text_returns_file_content() {
        let pdf_bytes = make_test_pdf(&["Hello World"]);
        let result = extract_pdf_text(pdf_bytes, None).unwrap();
        match result {
            ReadFileOutput::FileContent(fc) => {
                assert!(fc.raw_output.contains("Hello World"));
                assert!(fc.raw_output.contains("--- Page 1 ---"));
                assert!(fc.content.contains('\u{2192}'));
            }
            other => panic!("Expected FileContent, got {other:?}"),
        }
    }

    #[test]
    fn extract_pdf_text_multi_page() {
        let pdf_bytes = make_test_pdf(&["Page One", "Page Two"]);
        let result = extract_pdf_text(pdf_bytes, None).unwrap();
        match result {
            ReadFileOutput::FileContent(fc) => {
                assert!(fc.raw_output.contains("--- Page 1 ---"));
                assert!(fc.raw_output.contains("--- Page 2 ---"));
                assert!(fc.raw_output.contains("Page One"));
                assert!(fc.raw_output.contains("Page Two"));
            }
            other => panic!("Expected FileContent, got {other:?}"),
        }
    }

    #[test]
    fn extract_pdf_text_with_page_spec() {
        let pdf_bytes = make_test_pdf(&["First", "Second", "Third"]);
        let result = extract_pdf_text(pdf_bytes, Some("2")).unwrap();
        match result {
            ReadFileOutput::FileContent(fc) => {
                assert!(fc.raw_output.contains("--- Page 2 ---"));
                assert!(fc.raw_output.contains("Second"));
                assert!(!fc.raw_output.contains("--- Page 1 ---"));
                assert!(!fc.raw_output.contains("--- Page 3 ---"));
            }
            other => panic!("Expected FileContent, got {other:?}"),
        }
    }

    #[test]
    fn extract_pdf_text_invalid_pdf() {
        let err = extract_pdf_text(b"not a pdf".to_vec(), None).unwrap_err();
        assert!(err.contains("Failed to open PDF"), "got: {err}");
    }

    #[tokio::test]
    async fn handle_pdf_format_text() {
        let pdf_bytes = make_test_pdf(&["Test Content"]);
        let tmp = tempfile::TempDir::new().unwrap();
        let pdf_path = tmp.path().join("test.pdf");
        std::fs::write(&pdf_path, &pdf_bytes).unwrap();
        let result = handle_pdf(pdf_bytes, &pdf_path, None, Some("text"))
            .await
            .unwrap();
        match result {
            ReadFileOutput::FileContent(fc) => {
                assert!(fc.raw_output.contains("Test Content"));
                assert_eq!(fc.absolute_path, pdf_path);
            }
            other => panic!("Expected FileContent for format='text', got {other:?}"),
        }
    }

    #[tokio::test]
    async fn handle_pdf_format_image() {
        let pdf_bytes = make_test_pdf(&["Some Text"]);
        let path = std::path::Path::new("/tmp/test.pdf");
        let result = handle_pdf(pdf_bytes, path, None, Some("image"))
            .await
            .unwrap();
        assert!(matches!(result, ReadFileOutput::PdfPageImages(_)));
    }

    #[test]
    fn a_page_that_cannot_be_drawn_is_listed_not_left_blank() {
        let (pages, missing) = draw_pages(&[0, 1, 2], |i| match i {
            1 => Err("bad stream".to_string()),
            _ => Ok(vec![1, 2, 3]),
        })
        .unwrap();
        assert_eq!(
            pages.iter().map(|p| p.page_number).collect::<Vec<_>>(),
            [1, 3]
        );
        assert_eq!(missing, [2]);
        let (_, missing) =
            draw_pages(&[0, 1], |i| Ok(if i == 0 { Vec::new() } else { vec![9] })).unwrap();
        assert_eq!(missing, [1], "an empty picture is a missing one");
        let err = draw_pages(&[4], |_| Err("bad stream".to_string())).unwrap_err();
        assert!(
            err.contains("page 5") && err.contains("bad stream"),
            "{err}"
        );
    }

    #[test]
    fn render_pdf_pages_rejects_invalid_pdf() {
        let err = render_pdf_pages(b"not a pdf".to_vec(), None, 10).unwrap_err();
        assert!(err.contains("Failed to open PDF"), "got: {err}");
    }

    #[test]
    fn a_very_large_page_is_drawn_smaller() {
        let pdf = String::from_utf8(make_test_pdf(&["Big"])).unwrap();
        assert!(pdf.contains("[0 0 612 792]"), "test page box changed");
        let pdf = pdf.replace("[0 0 612 792]", "[0 0 9999 9999]").into_bytes();
        let size = pdf.len();
        let ReadFileOutput::PdfPageImages(out) = render_pdf_pages(pdf, None, size).unwrap() else {
            panic!("expected page images");
        };
        let jpeg = general_purpose::STANDARD
            .decode(&out.pages[0].data)
            .unwrap();
        let img = image::load_from_memory(&jpeg).unwrap();
        let pixels = u64::from(img.width()) * u64::from(img.height());
        assert!(pixels <= PDF_RENDER_MAX_PIXELS + 10_000, "{pixels} pixels");
        assert!(pixels > PDF_RENDER_MAX_PIXELS / 2, "{pixels} pixels");
    }
}
