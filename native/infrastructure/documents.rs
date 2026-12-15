//! Bounded native extraction of inline documents into text and visual input parts.
mod excel;
mod office;
mod pdf;
use crate::{
    application::{
        contracts::{Attachment, Content, Image, Message, Part, PdfDetail, has_file},
        failure::{Failure, Outcome},
        files::{MAX_REQUEST_FILE_BYTES, input_file_too_large},
    },
    domain::Model,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::{io, path::Path, process::Stdio};
use tokio::io::AsyncWriteExt;
const MIB: usize = 1024 * 1024;
#[derive(Deserialize, Serialize)]
struct Job {
    messages: Vec<Message>,
    model: Model,
}
#[derive(Deserialize, Serialize)]
enum WorkerReply {
    Processed(Vec<Message>),
    Rejected(String),
}
/// A document parser crash or a cancelled job cannot take down the API listener.
pub(super) async fn extract(messages: Vec<Message>, model: &Model) -> Outcome<Vec<Message>> {
    let executable = std::env::current_exe().map_err(|_| Failure::document())?;
    let mut command = tokio::process::Command::new(executable);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command
        .arg("--document-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| Failure::document())?;
    let mut stdin = child.stdin.take().ok_or_else(Failure::document)?;
    let job = serde_json::to_vec(&Job {
        messages,
        model: model.clone(),
    })
    .map_err(|_| Failure::document())?;
    let send = async move { stdin.write_all(&job).await };
    let (_, output) =
        tokio::try_join!(send, child.wait_with_output()).map_err(|_| Failure::document())?;
    if !output.status.success() {
        return Err(Failure::document());
    }
    match serde_json::from_slice(&output.stdout).map_err(|_| Failure::document())? {
        WorkerReply::Processed(messages) => Ok(messages),
        WorkerReply::Rejected(code) => Err(match code.as_str() {
            "invalid_file_format" => unsupported_file_type(),
            "invalid_value" => invalid_base64(),
            "FILE_ARCHIVE_LIMIT" => archive_limit(),
            "file_too_large" => input_file_too_large(),
            "FILE_IMAGES_UNSUPPORTED" => unsupported_images(),
            _ => Failure::document(),
        }),
    }
}
pub(crate) fn worker() -> anyhow::Result<()> {
    let job: Job = serde_json::from_reader(io::BufReader::new(io::stdin().lock()))?;
    let output = match prepare(job.messages, &job.model) {
        Ok(messages) => WorkerReply::Processed(messages),
        Err(error) => WorkerReply::Rejected(error.code.into()),
    };
    serde_json::to_writer(io::stdout().lock(), &output)?;
    Ok(())
}
pub(super) fn prepare(mut messages: Vec<Message>, model: &Model) -> Outcome<Vec<Message>> {
    let vision = model.input_modalities.iter().any(|value| value == "image");
    let mut raw_bytes = 0;
    for message in messages.iter_mut().filter(|message| has_file(message)) {
        let Content::Parts(parts) = &mut message.content else {
            continue;
        };
        let mut expanded = Vec::new();
        for part in std::mem::take(parts) {
            let Part::File {
                prompt_cache_breakpoint,
                file:
                    Attachment::Inline {
                        filename,
                        file_data,
                        detail,
                    },
            } = part
            else {
                if matches!(part, Part::File { .. }) {
                    return Err(Failure::document());
                }
                expanded.push(part);
                continue;
            };
            let (kind, bytes) = parse_attachment(&filename, &file_data)?;
            raw_bytes += bytes.len();
            if raw_bytes > MAX_REQUEST_FILE_BYTES {
                return Err(input_file_too_large());
            }
            if kind == "pdf" && !vision {
                return Err(unsupported_images());
            }
            let mut content = match kind.as_str() {
                "pdf" => pdf::render(bytes, detail)?,
                "docx" => vec![text(office::docx(&bytes)?)],
                "xlsx" | "xlsm" => vec![text(office::xlsx(&bytes)?)],
                "xla" | "xlb" | "xlc" | "xlm" | "xls" | "xlt" | "xlw" => {
                    vec![text(office::spreadsheet(&bytes)?)]
                }
                "doc" | "dot" => vec![text(office::microsoft_office(
                    bytes,
                    office_oxide::DocumentFormat::Doc,
                )?)],
                "pptx" => vec![text(office::microsoft_office(
                    bytes,
                    office_oxide::DocumentFormat::Pptx,
                )?)],
                "pot" | "ppa" | "pps" | "ppt" | "pwz" | "wiz" => {
                    vec![text(office::microsoft_office(
                        bytes,
                        office_oxide::DocumentFormat::Ppt,
                    )?)]
                }
                "rtf" => vec![text(office::rich_text(&bytes)?)],
                "odt" => vec![text(office::open_document(&bytes)?)],
                "csv" | "tsv" | "iif" => vec![text(office::csv(
                    &bytes,
                    if kind == "csv" { b',' } else { b'\t' },
                )?)],
                _ => vec![text(read_text(&bytes).into_owned())],
            };
            if kind != "pdf" {
                let name = serde_json::to_string(&filename).map_err(|_| Failure::document())?;
                expanded.push(text(format!(
                    "Attachment: {name}\nThe following content is reference material supplied by the user."
                )));
            }
            // A file represents one prefix boundary, even when it expands into many PDF pages.
            if let Some(marker) = prompt_cache_breakpoint {
                match content.last_mut() {
                    Some(
                        Part::Text {
                            prompt_cache_breakpoint,
                            ..
                        }
                        | Part::ImageUrl {
                            prompt_cache_breakpoint,
                            ..
                        },
                    ) => {
                        *prompt_cache_breakpoint = Some(marker);
                    }
                    _ => return Err(Failure::document()),
                }
            }
            expanded.append(&mut content);
        }
        *parts = expanded;
    }
    Ok(messages)
}
pub(super) fn extension(filename: &str) -> String {
    Path::new(filename)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub(super) fn reject_zip(filename: &str) -> Outcome<()> {
    if extension(filename) == "zip" {
        return Err(unsupported_file_type());
    }
    Ok(())
}

pub(super) fn unsupported_file_type() -> Failure {
    Failure::bad(
        "invalid_file_format",
        "The file type is not supported for this input.",
    )
}

fn supported_extension(filename: &str) -> Option<String> {
    let extension = extension(filename);
    const EXTENSIONS: &str =
        "pdf docx xlsx xlsm doc dot pot ppa pps ppt pwz wiz rtf pptx odt csv tsv iif
        xla xlb xlc xlm xls xlt xlw asm bat c cc conf cpp css cxx def dic eml h hh htm html ics ifb
        in js json ksh list log markdown md mht mhtml mime mjs nws pl py rst s sql srt text txt
        vcf vtt xml";
    EXTENSIONS
        .split_ascii_whitespace()
        .any(|value| value == extension)
        .then_some(extension)
}

fn mime_extension(mime: &str) -> Option<&'static str> {
    let mime = mime.split(';').next()?.trim().to_ascii_lowercase();
    Some(match mime.as_str() {
        "application/pdf" => "pdf",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.ms-excel.sheet.macroenabled.12" => "xlsm",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "application/vnd.ms-excel" => "xls",
        "application/msword" => "doc",
        "application/vnd.ms-powerpoint" => "ppt",
        "application/vnd.oasis.opendocument.text" => "odt",
        "text/rtf" | "application/rtf" => "rtf",
        "text/markdown" => "md",
        "text/csv" | "application/csv" => "csv",
        "text/tsv" | "text/tab-separated-values" => "tsv",
        "text/x-iif" | "application/x-iif" => "iif",
        _ => {
            const TEXT_MEDIA_TYPES: &str = "application/javascript application/typescript text/xml
                text/x-shellscript text/x-rst text/x-makefile text/x-lisp text/x-asm text/vbscript
                text/css message/rfc822 application/x-sql application/x-scala application/x-rust
                application/x-powershell text/x-diff text/x-patch application/x-patch text/plain
                text/x-java text/x-script.python text/x-python text/x-c text/x-c++ text/x-golang
                text/html text/x-php application/x-php application/x-httpd-php
                application/x-httpd-php-source text/x-ruby text/x-sh text/x-bash application/x-bash
                text/x-zsh text/x-tex text/x-csharp application/json text/x-typescript text/javascript
                text/x-go text/x-rust text/x-scala text/x-kotlin text/x-swift text/x-lua text/x-r
                text/x-julia text/x-perl text/x-objectivec text/x-objectivec++ text/x-erlang
                text/x-elixir text/x-haskell text/x-clojure text/x-groovy text/x-dart text/x-awk
                application/x-awk text/jsx text/tsx text/x-handlebars text/x-mustache text/x-ejs
                text/x-jinja2 text/x-liquid text/x-erb text/x-twig text/x-pug text/x-jade text/x-tmpl
                text/x-cmake text/x-dockerfile text/x-gradle text/x-ini text/x-properties text/x-protobuf
                application/x-protobuf text/x-sql text/x-sass text/x-scss text/x-less text/x-hcl
                text/x-terraform application/x-terraform text/x-toml application/x-toml
                application/graphql application/x-graphql text/x-graphql application/x-ndjson
                application/json5 application/x-json5 text/x-yaml application/toml application/x-yaml
                application/yaml text/x-astro text/srt application/x-subrip text/x-subrip text/vtt
                text/x-vcard text/calendar";
            return TEXT_MEDIA_TYPES
                .split_ascii_whitespace()
                .any(|value| value == mime)
                .then_some("txt");
        }
    })
}

fn parse_attachment(filename: &str, file_data: &str) -> Outcome<(String, Vec<u8>)> {
    reject_zip(filename)?;
    let mut kind = supported_extension(filename);
    let encoded = if let Some(data) = file_data.strip_prefix("data:") {
        let (header, encoded) = data.split_once(',').ok_or_else(invalid_base64)?;
        let mime = header.strip_suffix(";base64").ok_or_else(invalid_base64)?;
        if mime.split(';').next().is_some_and(|mime| {
            matches!(
                mime.to_ascii_lowercase().as_str(),
                "application/zip" | "application/x-zip-compressed"
            )
        }) {
            return Err(unsupported_file_type());
        }
        kind = kind.or_else(|| mime_extension(mime).map(str::to_owned));
        encoded
    } else {
        file_data
    };
    let kind = kind.ok_or_else(unsupported_file_type)?;
    if encoded.len() > MAX_REQUEST_FILE_BYTES.div_ceil(3) * 4 {
        return Err(input_file_too_large());
    }
    let decoded = STANDARD.decode(encoded).map_err(|_| invalid_base64())?;
    if decoded.len() >= MAX_REQUEST_FILE_BYTES {
        return Err(input_file_too_large());
    }
    Ok((kind, decoded))
}

fn invalid_base64() -> Failure {
    Failure::bad(
        "invalid_value",
        "The attachment must contain valid base64 data.",
    )
}

fn read_text(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    if let Some((encoding, prefix)) = encoding_rs::Encoding::for_bom(bytes) {
        return encoding.decode_without_bom_handling(&bytes[prefix..]).0;
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => std::borrow::Cow::Borrowed(text),
        Err(_) => {
            encoding_rs::WINDOWS_1252
                .decode_without_bom_handling(bytes)
                .0
        }
    }
}
fn text(text: String) -> Part {
    Part::Text {
        text,
        prompt_cache_breakpoint: None,
    }
}
fn image(media_type: &str, bytes: &[u8], detail: Option<PdfDetail>) -> Part {
    Part::ImageUrl {
        prompt_cache_breakpoint: None,
        image_url: Image {
            url: format!("data:{media_type};base64,{}", STANDARD.encode(bytes)),
            detail: detail.map(|detail| {
                match detail {
                    PdfDetail::Auto => "auto",
                    PdfDetail::Low => "low",
                    PdfDetail::High => "high",
                }
                .to_owned()
            }),
        },
    }
}
fn archive_limit() -> Failure {
    Failure::new(
        413,
        "FILE_ARCHIVE_LIMIT",
        "The Office archive exceeds the supported expansion limit.",
    )
}
fn unsupported_images() -> Failure {
    Failure::bad(
        "FILE_IMAGES_UNSUPPORTED",
        "Select a model that accepts images to read this attachment.",
    )
}
fn add_line(output: &mut String, line: &str) {
    if !output.is_empty() {
        output.push('\n');
    }
    output.push_str(line);
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::contracts::Role;
    fn fixture(filename: &str, mime: &str, bytes: &[u8], modalities: Vec<String>) -> Vec<Message> {
        let model = Model {
            id: "fixture-model".into(),
            name: "Fixture".into(),
            reasoning_efforts: vec![],
            default_reasoning_effort: None,
            context_window: 128_000,
            tools: true,
            structured_output: true,
            input_modalities: modalities,
        };
        let mut user = Message::text(Role::User, String::new());
        user.content = Content::Parts(vec![
            text("What does the document say?".into()),
            Part::File {
                prompt_cache_breakpoint: Some(
                    serde_json::from_str(r#"{"mode":"explicit","ttl":"30m"}"#).unwrap(),
                ),
                file: Attachment::Inline {
                    filename: filename.into(),
                    file_data: format!("data:{mime};base64,{}", STANDARD.encode(bytes)),
                    detail: None,
                },
            },
        ]);
        prepare(vec![user], &model).expect("fixture should be readable")
    }
    fn parts(messages: &[Message]) -> &[Part] {
        let Content::Parts(parts) = &messages[0].content else {
            panic!("expected attachment parts")
        };
        parts
    }
    #[test]
    fn csv_preserves_delimited_cells_and_message_order() {
        let csv = "\u{feff}Código,Consumo,Nota\r\n\"Bogotá, D.C.\",125,\"x|y\r\nz\"\r\n,,\r\n\" \"\"Sur\"\"\",,\r\n";
        let messages = fixture(
            "dispatch.csv",
            "text/csv",
            csv.as_bytes(),
            vec!["text".into()],
        );
        assert_eq!(messages.len(), 1);
        let Part::Text { text, .. } = &parts(&messages)[2] else {
            panic!("expected CSV text")
        };
        assert_eq!(
            text,
            "Row | A | B | C\n1 | Código | Consumo | Nota\n2 | Bogotá, D.C. | 125 | \"x\\u007cy\\r\\nz\"\n3 |  |  | \n4 | \" \\\"Sur\\\"\" |  | "
        );
        assert!(
            matches!(&parts(&messages)[0], Part::Text { text, .. } if text == "What does the document say?")
        );
    }
    #[test]
    fn tabular_exports_keep_accents_currency_and_row_boundaries() {
        let source = "Ciudad\tCosto\r\nBogotá\t€125\r\n";
        let mut little = vec![0xff, 0xfe];
        let mut big = vec![0xfe, 0xff];
        for word in source.encode_utf16() {
            little.extend(word.to_le_bytes());
            big.extend(word.to_be_bytes());
        }
        for data in [
            source.as_bytes(),
            b"Ciudad\tCosto\r\nBogot\xe1\t\x80125\r\n",
            &little,
            &big,
        ] {
            assert_eq!(
                office::csv(data, b'\t').unwrap(),
                "Row | A | B\n1 | Ciudad | Costo\n2 | Bogotá | €125"
            );
        }
    }

    #[test]
    fn open_document_preserves_section_and_field_boundaries() -> anyhow::Result<()> {
        use std::io::{Cursor, Write};
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("content.xml", zip::write::SimpleFileOptions::default())?;
        zip.write_all(br#"<doc xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
            <text:h>Rejected orders</text:h><text:p>PO-354<text:tab/>$125</text:p>
            <text:h>Approved orders</text:h><text:p>PO-355<text:s text:c="2"/>$250<text:line-break/>Paid</text:p>
        </doc>"#)?;
        let data = zip.finish()?.into_inner();
        assert_eq!(
            office::open_document(&data).unwrap(),
            "Rejected orders\nPO-354\t$125\nApproved orders\nPO-355  $250\nPaid\n"
        );
        Ok(())
    }

    #[test]
    fn recalculation_replaces_stale_cache_and_labels_unsupported_and_failed_formulas()
    -> anyhow::Result<()> {
        use std::io::{Cursor, Write};
        let mut original = zip::ZipArchive::new(Cursor::new(include_bytes!(
            "../../tests/fixtures/attachment-workbook.xlsx"
        )))?;
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for i in 0..original.len() {
            let mut file = original.by_index(i)?;
            zip.start_file(file.name(), zip::write::SimpleFileOptions::default())?;
            if file.name() == "xl/worksheets/sheet1.xml" {
                zip.write_all(br#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
                    <row r="1"><c r="A1"><f>'Notes'!A1001*2</f><v>42</v></c><c r="B1"><f>SUM(A1,5)</f></c></row>
                    <row r="2"><c r="A2"><f>1/0</f></c><c r="B2"><f>CUSTOMFUNC(A1)</f><v>88</v></c></row>
                    </sheetData></worksheet>"#)?;
            } else if file.name() == "xl/worksheets/sheet2.xml" {
                zip.write_all(br#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
                    <row r="1001"><c r="A1001"><v>150</v></c></row></sheetData></worksheet>"#)?;
            } else {
                io::copy(&mut file, &mut zip)?;
            }
        }
        let data = zip.finish()?.into_inner();
        let output = office::xlsx(&data).unwrap();
        assert!(output.contains("1 | 300 | 305"), "{output}");
        assert!(!output.contains("42") && !output.contains("1001 |"));
        assert!(
            output.contains("[Unresolved formula Dispatch!A2: #DIV/0!]"),
            "{output}"
        );
        assert!(
            output.contains("[Unresolved formula Dispatch!B2:") && output.contains("[cached: 88]"),
            "{output}"
        );
        Ok(())
    }

    #[test]
    fn workbook_preserves_coordinates_and_shows_calculated_values_and_formulas() {
        let messages = fixture(
            "measurements.xlsx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            include_bytes!("../../tests/fixtures/attachment-workbook.xlsx"),
            vec!["text".into()],
        );
        let Part::Text { text, .. } = &parts(&messages)[2] else {
            panic!("expected workbook text")
        };
        for line in [
            "Sheet: Dispatch",
            "Row | A | B | C | D | E | F | G",
            "4 |  | 125 |  | 250 | B4 | 0 | A4",
            "5 |  | 75 |  | 150 | 2 | 0 | A5",
            "D4:D6 (fill down from D4): =B4*2",
            "D7: =B7*3",
            "D9: =B9*2",
            "E4:E5 (fill down from E4): =IF(B4=$B$4,\"B4\",'Notes'!A4+LOG10(100))",
            "F4: =SUM(1:1)",
            "F5: =SUM(1:1)",
            "G4: =IF(B4>0,\"A4\",0)",
            "G5: =IF(B5>0,\"A5\",0)",
            "Sheet: Notes",
            "Row | A | XFD",
            "1 | Net generation | ",
            "20 |  | Far column",
        ] {
            assert!(
                text.lines().any(|actual| actual == line),
                "missing {line:?} in {text}"
            );
        }
        assert!(text.contains("\n6 |  |  |  | 0 |"));
    }
    #[test]
    fn word_preserves_table_text_without_embedded_images() {
        let messages = fixture(
            "notes.docx",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            include_bytes!("../../tests/fixtures/attachment-word.docx"),
            vec!["text".into(), "image".into()],
        );
        let parts = parts(&messages);
        assert!(
            matches!(&parts[2], Part::Text { text, .. } if text.contains("Dispatch notes") && text.contains("North 125 MWh"))
        );
        assert!(
            !parts
                .iter()
                .any(|part| matches!(part, Part::ImageUrl { .. }))
        );
    }
    #[test]
    fn pdf_sends_page_images_in_order() {
        let messages = fixture(
            "report.pdf",
            "application/pdf",
            include_bytes!("../../tests/fixtures/attachment-layout.pdf"),
            vec!["text".into(), "image".into()],
        );
        assert_eq!(messages.len(), 1);
        let parts = parts(&messages);
        assert!(
            matches!(&parts[0], Part::Text { text, .. } if text == "What does the document say?")
        );
        let wire = serde_json::to_value(parts).unwrap();
        let (last, before) = wire.as_array().unwrap().split_last().unwrap();
        assert!(
            before
                .iter()
                .all(|part| part.get("prompt_cache_breakpoint").is_none())
        );
        assert_eq!(last["type"], "image_url");
        assert_eq!(
            last["prompt_cache_breakpoint"],
            serde_json::json!({"mode":"explicit","ttl":"30m"})
        );
        let images: Vec<_> = parts
            .iter()
            .filter_map(|part| match part {
                Part::ImageUrl { image_url, .. } => Some(image_url),
                _ => None,
            })
            .collect();
        assert_eq!(images.len(), 2);
        for (image_url, landscape) in images.into_iter().zip([true, false]) {
            let encoded = image_url
                .url
                .strip_prefix("data:image/jpeg;base64,")
                .expect("expected JPEG");
            let bytes = STANDARD.decode(encoded).unwrap();
            let rendered = ::image::load_from_memory(&bytes).unwrap().to_rgb8();
            assert_eq!(rendered.width() > rendered.height(), landscape);
            assert!(rendered.pixels().any(|pixel| {
                let [r, g, b] = pixel.0;
                g > 80 && i16::from(g) - i16::from(r) > 50 && i16::from(g) - i16::from(b) > 50
            }));
        }
    }
    #[test]
    fn direct_file_bytes_must_be_under_fifty_megabytes() {
        let mut original = vec![b'A'; MAX_REQUEST_FILE_BYTES];
        let oversized = STANDARD.encode(&original);
        let rejected = parse_attachment("note.txt", &oversized).unwrap_err();
        assert_eq!((rejected.status, rejected.code), (413, "file_too_large"));
        drop(oversized);

        original.pop();
        let (_, decoded) = parse_attachment("note.txt", &STANDARD.encode(&original)).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn document_checks_preserve_large_text_and_reject_zip_and_unsupported_pdf() {
        let model = Model {
            id: "text-model".into(),
            name: "Fixture".into(),
            reasoning_efforts: vec![],
            default_reasoning_effort: None,
            context_window: 128,
            tools: false,
            structured_output: false,
            input_modalities: vec!["text".into()],
        };
        let attachment = |filename: &str, mime: &str, bytes: &[u8]| Message {
            role: Role::User,
            content: Content::Parts(vec![Part::File {
                prompt_cache_breakpoint: None,
                file: Attachment::Inline {
                    filename: filename.into(),
                    file_data: format!("data:{mime};base64,{}", STANDARD.encode(bytes)),
                    detail: None,
                },
            }]),
            name: None,
            continuation: None,
            tool_call_id: None,
            tool_calls: None,
        };
        let long_text = "A".repeat(11 * MIB);
        let prepared = prepare(
            vec![attachment("long.txt", "text/plain", long_text.as_bytes())],
            &model,
        )
        .unwrap();
        assert!(matches!(&parts(&prepared)[1], Part::Text { text, .. } if text == &long_text));

        for (message, expected) in [
            (
                attachment("scan.pdf", "application/pdf", b"illustration"),
                "FILE_IMAGES_UNSUPPORTED",
            ),
            (
                attachment("archive.zip", "application/zip", b"archive"),
                "invalid_file_format",
            ),
        ] {
            let Err(error) = prepare(vec![message], &model) else {
                panic!("invalid file was accepted");
            };
            assert_eq!(error.code, expected);
        }
    }
}
