use ceb2pdf_core::{
    ConvertOptions, OutputFormat, convert_file_with_options,
    layout::extract_page_plain_text,
    pdf::{PdfOptions, transform_pdf},
    stamp::{SealStamp, StampRect},
};
use std::{fmt::Write, fs, path::PathBuf};

struct Scratch(PathBuf);
impl Scratch {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ceb2pdf-{label}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn stamped_sample() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/03_edu_canteen.ceb")
}

// Handwritten PDF objects. Compute only byte offsets and stream lengths here.
fn fixture_pdf(objects: &[&str]) -> Vec<u8> {
    let mut pdf = String::from("%PDF-1.4\n");
    let size = objects.len() + 1;
    let mut xref = format!("xref\n0 {size}\n0000000000 65535 f \n");
    for (i, obj) in objects.iter().enumerate() {
        writeln!(xref, "{:010} 00000 n ", pdf.len()).unwrap();
        writeln!(pdf, "{} 0 obj\n{obj}\nendobj", i + 1).unwrap();
    }
    let offset = pdf.len();
    writeln!(
        pdf,
        "{xref}trailer\n<< /Root 1 0 R /Size {size} >>\nstartxref\n{offset}\n%%EOF"
    )
    .unwrap();
    pdf.into_bytes()
}

fn stream(data: &str) -> String {
    format!("<< /Length {} >>\nstream\n{data}\nendstream", data.len())
}

fn text_pdf(resources: &str, encoding: &str, cmap: &str, hex: &str) -> Vec<u8> {
    fixture_pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>",
        &format!("<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /Resources {resources} >>"),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 5 0 R >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 5 0 R >>",
        &stream(&format!("BT /F1 16 Tf 100 650 Td <{hex}> Tj ET")),
        &format!(
            "<< /Type /Font /Subtype /Type0 /BaseFont /STSong-Light /Encoding /{encoding} /DescendantFonts [8 0 R] /ToUnicode 7 0 R >>"
        ),
        &stream(&format!("begincmap\n{cmap}\nendcmap")),
        "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /STSong-Light /CIDSystemInfo << /Registry (Adobe) /Ordering (GB1) /Supplement 2 >> >>",
        "<< /Font << /F1 6 0 R >> /XObject 10 0 R >>",
        "<< /Logo 11 0 R >>",
        "<< /Type /XObject /Subtype /Form /BBox [0 0 1 1] /Length 0 >>\nstream\n\nendstream",
    ])
}

const FONT: &str = "<< /Font << /F1 6 0 R >> >>";
const FIXED: &str = "1 begincodespacerange <0000> <FFFF> endcodespacerange
1 beginbfchar <0001> <4E2D> endbfchar";

#[test]
fn partial_cmap_keeps_ascii_and_double_byte_codes_aligned() {
    for prefix in [
        "2 begincodespacerange <00> <7F> <8140> <FEFE> endcodespacerange",
        "",
    ] {
        let cmap = format!("{prefix}\n1 beginbfchar <D6D0> <4E2D> endbfchar");
        let pdf = text_pdf(FONT, "GBK-EUC-H", &cmap, "4142D6D03132");
        assert_eq!(extract_page_plain_text(&pdf, 0).unwrap(), "AB中12");
    }
    for (encoding, cmap) in [
        ("Identity-H", FIXED),
        ("Custom-H", FIXED),
        ("Identity-V", "1 beginbfchar <0001> <4E2D> endbfchar"),
    ] {
        let pdf = text_pdf(FONT, encoding, cmap, "004100010042");
        assert_eq!(extract_page_plain_text(&pdf, 0).unwrap(), "A中B");
    }
    let cmap = "2 begincodespacerange <00> <7F> <8100> <FFFF> endcodespacerange
        1 beginbfchar <8140> <4E2D> endbfchar";
    let pdf = text_pdf(FONT, "Custom-H", cmap, "4142814031");
    assert_eq!(extract_page_plain_text(&pdf, 0).unwrap(), "AB中1");
}

#[test]
fn adding_seals_preserves_inherited_resources_and_sibling_page() {
    let stamp = SealStamp {
        page: 2,
        rect: StampRect {
            left: 20.,
            top: 20.,
            right: 40.,
            bottom: 40.,
        },
        signer: None,
        seal_id: None,
        width: 1,
        height: 1,
        rgba: vec![255, 0, 0, 255],
    };
    for resources in [
        FONT,
        "9 0 R",
        "<< /Font << /F1 6 0 R >> /XObject << /Logo 11 0 R >> >>",
    ] {
        let pdf = text_pdf(resources, "Identity-H", FIXED, "0001000100010001");
        let (out, stats) = transform_pdf(
            &pdf,
            None,
            std::slice::from_ref(&stamp),
            &[],
            &PdfOptions::default(),
        )
        .unwrap();
        assert_eq!(stats.stamps_embedded, 1);
        for page in 0..2 {
            assert_eq!(extract_page_plain_text(&out, page).unwrap(), "中中中中");
        }
        let output = String::from_utf8_lossy(&out);
        assert!(output.contains("/CebSeal0 "));
        let object = |id| {
            output
                .split_once(&format!("\n{id} 0 obj"))
                .unwrap()
                .1
                .split_once("endobj")
                .unwrap()
                .0
        };
        for id in [2, 3, 9, 10] {
            assert!(!object(id).contains("/CebSeal0 "));
        }
        assert!(object(4).contains("/CebSeal0 "));
        if resources != FONT {
            assert!(output.contains("/Logo 11 0 R"));
            assert!(object(4).contains("/Logo 11 0 R"));
        }
    }
}

#[test]
fn markdown_only_retains_seal_labels_unless_disabled() {
    let dir = Scratch::new("md");
    let out = dir.0.join("out.md");
    let mut opts = ConvertOptions {
        format: OutputFormat::Markdown,
        ..Default::default()
    };
    for (enabled, count) in [(true, 2), (false, 0)] {
        opts.pdf.embed_stamps = enabled;
        convert_file_with_options(&stamped_sample(), Some(&out), &opts).unwrap();
        assert_eq!(
            fs::read_to_string(&out)
                .unwrap()
                .matches("![电子签章")
                .count(),
            count
        );
    }
}

#[test]
fn explicit_verification_rejects_bad_streams_in_every_format() {
    let dir = Scratch::new("verify");
    let input = dir.0.join("bad.ceb");
    let pdf = fixture_pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /Metadata 5 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R >>",
        &stream("BT /F1 16 Tf 100 650 Td (Text) Tj ET"),
        "<< /Type /Metadata /Subtype /XML /Length 4 /Filter /FlateDecode >>\nstream\nbad!\nendstream",
    ]);
    // CEB 2.50 with one 17-byte section entry at offset 22, body at offset 39.
    let mut raw = b"Founder CEB 2.50\x11\0\0\0\x01\0\x01\0\0\0\0\0\0\0\0\x27\0\0\0".to_vec();
    raw.extend_from_slice(&(pdf.len() as u32).to_le_bytes());
    raw.extend_from_slice(&pdf);
    fs::write(&input, raw).unwrap();
    let out = dir.0.join("out");
    for format in [
        OutputFormat::Pdf,
        OutputFormat::Markdown,
        OutputFormat::Docx,
    ] {
        let mut opts = ConvertOptions {
            format,
            ..Default::default()
        };
        opts.pdf.verify_streams = true;
        assert!(
            convert_file_with_options(&input, Some(&out), &opts).is_err(),
            "{format:?}"
        );
        assert!(!out.exists());
    }
    convert_file_with_options(&input, Some(&out), &ConvertOptions::default()).unwrap();
}

#[cfg(windows)]
#[test]
fn failed_replacement_never_truncates_a_file_open_for_writing() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = Scratch::new("sharing");
    let out = dir.0.join("old.pdf");
    fs::write(&out, b"previous export").unwrap();
    // Permit reads and writes but block delete/rename, as some Windows viewers do.
    let handle = fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&out)
        .unwrap();
    let result =
        convert_file_with_options(&stamped_sample(), Some(&out), &ConvertOptions::default());
    assert!(result.is_err());
    assert_eq!(fs::read(&out).unwrap(), b"previous export");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    drop(handle);
    convert_file_with_options(&stamped_sample(), Some(&out), &ConvertOptions::default()).unwrap();
    assert!(fs::read(&out).unwrap().starts_with(b"%PDF-"));
}

#[test]
fn a_batch_directory_cannot_turn_into_an_extensionless_file_after_preflight() {
    let dir = Scratch::new("vanished");
    let output = dir.0.join("exports");
    let sample = stamped_sample();
    let opts = ConvertOptions::default();
    ceb2pdf_core::output::prepare_batch_outputs([(
        sample.as_path(),
        Some(output.as_path()),
        opts.format,
    )])
    .unwrap();
    fs::remove_dir(&output).unwrap();
    let result = ceb2pdf_core::convert_file_to_directory(&sample, Some(&output), &opts).unwrap();
    let expected = output.join("03_edu_canteen.pdf");
    assert_eq!(result.written_files, std::slice::from_ref(&expected));
    assert!(expected.is_file());
}

#[test]
fn legal_long_destination_uses_short_temporary_name() {
    let dir = Scratch::new("long");
    let out = dir.0.join(format!("{}.pdf", "a".repeat(239)));
    convert_file_with_options(&stamped_sample(), Some(&out), &ConvertOptions::default()).unwrap();
    assert!(fs::read(&out).unwrap().starts_with(b"%PDF-"));
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}
