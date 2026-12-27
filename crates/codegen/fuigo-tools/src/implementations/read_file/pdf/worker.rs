//! One document per child. A short metadata frame precedes the unescaped payloads.

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose;
use fuigo_tty_utils::child_limits;
use serde::{Deserialize, Serialize};

use super::{
    MAX_PDF_BYTES, PDF_AUTO_READ_THRESHOLD, PDF_MAX_PAGES_PER_READ, PDF_PROCESS_TIMEOUT,
    PDF_RENDER_DPI, PDF_RENDER_JPEG_QUALITY, PDF_RENDER_MAX_PIXELS, parse_page_range,
    raw_text_to_file_content,
};
use crate::types::output::{PdfPageImage, PdfPageImages, ReadFileOutput};

pub(super) const SUBCOMMAND: &str = "__pdf-read";
pub(super) const VERSION: &[u8; 4] = b"PDF\x01";
pub(super) const MAX_HEADER: usize = 8192;
pub(super) const MEMORY_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
const MAX_IMAGES: usize = 128 * 1024 * 1024;
const MAX_TEXT: usize = 32 * 1024 * 1024;
const MAX_ERROR: usize = 8192;
pub(super) static HOST: AtomicBool = AtomicBool::new(false);

#[derive(Serialize, Deserialize)]
pub(super) enum Operation {
    Text(Option<String>),
    Images(Option<String>),
    All,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) enum Header {
    Text(usize, usize),
    Images {
        total: usize,
        pages: Vec<(usize, usize)>,
        missing: Vec<usize>,
    },
    All(usize),
    Error(usize),
}

impl Header {
    pub(super) fn valid(&self, op: &Operation) -> bool {
        match (self, op) {
            (Self::Error(n), _) => (1..=MAX_ERROR).contains(n),
            (Self::All(n), Operation::All) => (1..=MAX_TEXT).contains(n),
            (Self::Text(raw, numbered), Operation::Text(_)) => {
                *raw > 0 && numbered > raw && raw.saturating_add(*numbered) <= MAX_TEXT
            }
            (
                Self::Images {
                    total,
                    pages,
                    missing,
                },
                Operation::Images(spec),
            ) => {
                let Ok(indices) = resolve_pages(spec.as_deref(), *total) else {
                    return false;
                };
                let mut numbers: Vec<_> = pages.iter().map(|p| p.0).collect();
                numbers.extend_from_slice(missing);
                numbers.sort_unstable();
                !pages.is_empty()
                    && numbers.into_iter().eq(indices.iter().map(|i| i + 1))
                    && pages.windows(2).all(|p| p[0].0 < p[1].0)
                    && missing.windows(2).all(|p| p[0] < p[1])
                    && pages.iter().all(|(_, len)| *len > 0 && len % 4 == 0)
                    && pages
                        .iter()
                        .fold(0usize, |sum, (_, len)| sum.saturating_add(*len))
                        <= MAX_IMAGES
            }
            _ => false,
        }
    }
}

/// Called at process entry by the two binaries that implement this protocol.
#[doc(hidden)]
pub fn dispatch_pdf_read() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(SUBCOMMAND)) {
        HOST.store(true, Ordering::Relaxed);
        return;
    }
    let ok = args.next().is_none() && run(MEMORY_LIMIT).is_ok();
    std::process::exit(i32::from(!ok));
}

pub(super) fn install_limits(bytes: u64) -> bool {
    #[cfg(target_os = "linux")]
    {
        // No parent-death signal: it fires when the spawning thread ends, and runtime threads come and go.
        // The watchdog ends a child whose parent is gone.
        child_limits::cap_child_address_space(bytes).is_ok()
    }
    #[cfg(target_os = "macos")]
    {
        use fuigo_tty_utils::sample_process_memory;
        sample_process_memory().footprint_bytes.is_some()
            && std::thread::Builder::new()
                .spawn(move || {
                    loop {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        if sample_process_memory()
                            .footprint_bytes
                            .is_some_and(|n| n > bytes)
                        {
                            std::process::exit(3);
                        }
                    }
                })
                .is_ok()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = bytes;
        cfg!(windows) // The parent applies the job limit before writing stdin.
    }
}

pub(super) fn run(limit: u64) -> io::Result<()> {
    let _ = child_limits::start_watchdog("pdf-watchdog", PDF_PROCESS_TIMEOUT);
    let limited = install_limits(limit);
    let mut output = io::stdout().lock();
    output.write_all(VERSION)?;
    output.write_all(&[u8::from(limited)])?;
    output.flush()?;

    let mut input = io::stdin().lock();
    let mut prefix = [0; 4];
    input.read_exact(&mut prefix)?;
    let len = u32::from_be_bytes(prefix) as usize;
    if len > MAX_HEADER {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut header = vec![0; len];
    input.read_exact(&mut header)?;
    let (op, size): (Operation, usize) = serde_json::from_slice(&header)?;
    if size > MAX_PDF_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; size];
    input.read_exact(&mut bytes)?;
    if input.read(&mut [0])? != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }

    let result = match &op {
        Operation::All => {
            extract_pdf_plain_text_cursor(bytes).map(|text| (Header::All(text.len()), vec![text]))
        }
        Operation::Text(spec) => extract_pdf_text(bytes, spec.as_deref()).and_then(|out| {
            let ReadFileOutput::FileContent(fc) = out else {
                return Err("Expected PDF text".into());
            };
            Ok((
                Header::Text(fc.raw_output.len(), fc.content.len()),
                vec![fc.raw_output, fc.content],
            ))
        }),
        Operation::Images(spec) => render_pdf_pages(bytes, spec.as_deref(), size).and_then(|out| {
            let ReadFileOutput::PdfPageImages(images) = out else {
                return Err("Expected PDF images".into());
            };
            let (pages, data) = images
                .pages
                .into_iter()
                .map(|p| ((p.page_number, p.data.len()), p.data))
                .unzip();
            Ok((
                Header::Images {
                    total: images.total_pages,
                    pages,
                    missing: images.missing_pages,
                },
                data,
            ))
        }),
    };
    let (header, payloads) = match result {
        Ok((header, data)) if header.valid(&op) => (header, data),
        Err(e) if !e.is_empty() && e.len() <= MAX_ERROR => (Header::Error(e.len()), vec![e]),
        _ => {
            let msg = "PDF result exceeds the size limit. Ask for fewer pages.";
            (Header::Error(msg.len()), vec![msg.to_owned()])
        }
    };
    let header = serde_json::to_vec(&header)?;
    if header.len() > MAX_HEADER {
        return Err(io::ErrorKind::InvalidData.into());
    }
    output.write_all(&(header.len() as u32).to_be_bytes())?;
    output.write_all(&header)?;
    for data in payloads {
        output.write_all(data.as_bytes())?;
    }
    output.flush()
}

fn open_pdf_document(bytes: Vec<u8>) -> Result<(pdf_oxide::PdfDocument, usize), String> {
    let doc = pdf_oxide::PdfDocument::from_bytes(bytes)
        .map_err(|e| format!("Failed to open PDF: {e}"))?;

    let page_count = doc
        .page_count()
        .map_err(|e| format!("Failed to read PDF page count: {e}"))?;

    if page_count == 0 {
        return Err("PDF has no pages".to_string());
    }

    Ok((doc, page_count))
}

fn open_pdf_and_resolve_pages(
    bytes: Vec<u8>,
    pages_spec: Option<&str>,
) -> Result<(pdf_oxide::PdfDocument, usize, Vec<usize>), String> {
    let (doc, page_count) = open_pdf_document(bytes)?;

    let page_indices = resolve_pages(pages_spec, page_count)?;
    Ok((doc, page_count, page_indices))
}

fn resolve_pages(pages_spec: Option<&str>, page_count: usize) -> Result<Vec<usize>, String> {
    match pages_spec {
        Some(spec) => parse_page_range(spec, page_count),
        None => {
            if page_count > PDF_AUTO_READ_THRESHOLD {
                return Err(format!(
                    "PDF has {} pages which exceeds the {} page auto-read limit. \
                     Use the `pages` parameter to specify which pages to read \
                     (e.g. pages=\"1-5\"). Maximum {} pages per call.",
                    page_count, PDF_AUTO_READ_THRESHOLD, PDF_MAX_PAGES_PER_READ
                ));
            }
            Ok((0..page_count).collect())
        }
    }
}

pub(super) fn render_pdf_pages(
    bytes: Vec<u8>,
    pages_spec: Option<&str>,
    file_size: usize,
) -> Result<ReadFileOutput, String> {
    let (doc, page_count, page_indices) = open_pdf_and_resolve_pages(bytes, pages_spec)?;

    let mut opts = pdf_oxide::rendering::RenderOptions::with_dpi(PDF_RENDER_DPI)
        .as_jpeg(PDF_RENDER_JPEG_QUALITY);
    opts.max_output_pixels = PDF_RENDER_MAX_PIXELS;

    let (pages, missing_pages) = draw_pages(&page_indices, |page_idx| {
        pdf_oxide::rendering::render_page(&doc, page_idx, &opts)
            .map(|image| image.data)
            .map_err(|e| e.to_string())
    })?;

    Ok(ReadFileOutput::PdfPageImages(PdfPageImages {
        pages,
        total_pages: page_count,
        file_size,
        missing_pages,
    }))
}

/// Draws each page with `draw`. A page that cannot be drawn (an error, or no data) is listed as missing instead of
/// coming out blank; only when no page at all could be drawn is that an error.
pub(super) fn draw_pages(
    page_indices: &[usize],
    mut draw: impl FnMut(usize) -> Result<Vec<u8>, String>,
) -> Result<(Vec<PdfPageImage>, Vec<usize>), String> {
    let mut pages = Vec::with_capacity(page_indices.len());
    let mut missing = Vec::new();
    let mut first_failure = None;
    for &page_idx in page_indices {
        match draw(page_idx) {
            Ok(data) if !data.is_empty() => pages.push(PdfPageImage {
                data: general_purpose::STANDARD.encode(&data),
                mime_type: "image/jpeg".to_string(),
                page_number: page_idx + 1,
            }),
            outcome => {
                let why = outcome.err().unwrap_or_else(|| "no picture".to_string());
                first_failure
                    .get_or_insert(format!("Failed to render page {}: {why}", page_idx + 1));
                missing.push(page_idx + 1);
            }
        }
    }
    match first_failure {
        Some(failure) if pages.is_empty() => Err(failure),
        _ => Ok((pages, missing)),
    }
}

enum PageTextStyle {
    FuigoBuild,
    Cursor { total_pages: usize },
}

fn append_page_body(text: &mut String, doc: &pdf_oxide::PdfDocument, page_idx: usize) {
    match doc.extract_text(page_idx) {
        Ok(page_text) => text.push_str(&page_text),
        Err(e) => {
            writeln!(
                text,
                "[Failed to extract text from page {}: {e}]",
                page_idx + 1
            )
            .ok();
        }
    }
}

fn extract_page_texts(
    doc: &pdf_oxide::PdfDocument,
    page_indices: &[usize],
    style: PageTextStyle,
) -> Result<String, String> {
    let mut text = String::new();
    for (i, &page_idx) in page_indices.iter().enumerate() {
        if i > 0 {
            text.push('\n');
        }
        match style {
            PageTextStyle::FuigoBuild => {
                writeln!(&mut text, "--- Page {} ---", page_idx + 1).ok();
            }
            PageTextStyle::Cursor { .. } => {}
        }
        append_page_body(&mut text, doc, page_idx);
        if let PageTextStyle::Cursor { total_pages } = style {
            text.push_str("\n\n");
            let _ = writeln!(&mut text, "-- {} of {} --", page_idx + 1, total_pages);
            if i + 1 < page_indices.len() {
                text.push('\n');
            }
        }
    }
    Ok(text)
}

fn extract_pdf_plain_text(bytes: Vec<u8>, style: PageTextStyle) -> Result<String, String> {
    let (doc, page_count) = open_pdf_document(bytes)?;
    let page_indices: Vec<usize> = (0..page_count).collect();
    let style = match style {
        PageTextStyle::FuigoBuild => PageTextStyle::FuigoBuild,
        PageTextStyle::Cursor { .. } => PageTextStyle::Cursor {
            total_pages: page_count,
        },
    };
    extract_page_texts(&doc, &page_indices, style)
}

/// Extract plain text from all PDF pages (no auto-read page limit).
#[cfg(test)]
pub(super) fn extract_pdf_plain_text_all(bytes: Vec<u8>) -> Result<String, String> {
    extract_pdf_plain_text(bytes, PageTextStyle::FuigoBuild)
}

/// Plain text from all PDF pages in the `Read` format.
pub(super) fn extract_pdf_plain_text_cursor(bytes: Vec<u8>) -> Result<String, String> {
    extract_pdf_plain_text(bytes, PageTextStyle::Cursor { total_pages: 0 })
}

pub(super) fn extract_pdf_text(
    bytes: Vec<u8>,
    pages_spec: Option<&str>,
) -> Result<ReadFileOutput, String> {
    let (doc, _page_count, page_indices) = open_pdf_and_resolve_pages(bytes, pages_spec)?;
    let text = extract_page_texts(&doc, &page_indices, PageTextStyle::FuigoBuild)?;
    Ok(raw_text_to_file_content(text))
}
