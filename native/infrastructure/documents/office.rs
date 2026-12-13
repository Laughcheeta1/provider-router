//! Extract Office text and spreadsheet rows from uploaded documents.

use super::{Failure, MIB, Outcome, add_line, archive_limit, excel, read_text};
use calamine::{DataType, Reader, Sheets, Xlsx, expand_shared_formula, open_workbook_auto_from_rs};
use quick_xml::{Reader as XmlReader, events::Event};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Cursor, Read},
};
use zip::ZipArchive;

type OfficeArchive<'a> = ZipArchive<Cursor<&'a [u8]>>;
const MAX_ARCHIVE_BYTES: usize = 64 * MIB;
const SPREADSHEET_ROWS: u32 = 1000;

pub(super) fn csv(bytes: &[u8], delimiter: u8) -> Outcome<String> {
    let input = read_text(bytes);
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(false)
        .flexible(true)
        .from_reader(input.as_bytes());
    let mut rows = String::new();
    let mut width = 0;
    for (offset, record) in reader.records().take(SPREADSHEET_ROWS as usize).enumerate() {
        let record = record.map_err(|_| Failure::document())?;
        width = width.max(record.len());
        add_line(&mut rows, &grid_row(offset + 1, record.iter()));
    }
    if rows.is_empty() {
        return Err(Failure::document());
    }
    let mut output = grid_header((0..width).map(|column| column as u32));
    add_line(&mut output, &rows);
    Ok(output)
}

pub(super) fn docx(bytes: &[u8]) -> Outcome<String> {
    let mut archive = office_archive(bytes)?;
    let mut document = String::new();
    archive
        .by_name("word/document.xml")
        .map_err(|_| Failure::document())?
        .take(MAX_ARCHIVE_BYTES as u64 + 1)
        .read_to_string(&mut document)
        .map_err(|_| Failure::document())?;
    if document.len() > MAX_ARCHIVE_BYTES {
        return Err(archive_limit());
    }
    word_text(&document)
}

fn word_text(document: &str) -> Outcome<String> {
    let mut reader = XmlReader::from_str(document);
    let mut output = String::new();
    let mut inside_text = false;
    loop {
        match reader.read_event().map_err(|_| Failure::document())? {
            Event::Start(node) if node.local_name().as_ref() == b"t" => inside_text = true,
            Event::End(node) if node.local_name().as_ref() == b"t" => inside_text = false,
            Event::End(node) if matches!(node.local_name().as_ref(), b"p" | b"tr") => {
                if !output.is_empty() && !output.ends_with('\n') {
                    output.push('\n');
                }
            }
            Event::Empty(node) if matches!(node.local_name().as_ref(), b"br" | b"tab") => {
                output.push(if node.local_name().as_ref() == b"br" {
                    '\n'
                } else {
                    '\t'
                });
            }
            Event::Text(value) if inside_text => {
                output.push_str(&value.decode().map_err(|_| Failure::document())?);
            }
            Event::CData(value) if inside_text => {
                output.push_str(&value.decode().map_err(|_| Failure::document())?);
            }
            Event::GeneralRef(value) if inside_text => {
                if let Some(character) =
                    value.resolve_char_ref().map_err(|_| Failure::document())?
                {
                    output.push(character);
                } else {
                    output.push(
                        match value.decode().map_err(|_| Failure::document())?.as_ref() {
                            "amp" => '&',
                            "lt" => '<',
                            "gt" => '>',
                            "quot" => '"',
                            "apos" => '\'',
                            _ => return Err(Failure::document()),
                        },
                    );
                }
            }
            Event::DocType(_) => return Err(Failure::document()),
            Event::Eof => return Ok(output.trim().to_owned()),
            _ => (),
        }
    }
}

pub(super) fn xlsx(bytes: &[u8]) -> Outcome<String> {
    office_archive(bytes)?;
    let workbook = Xlsx::new(Cursor::new(bytes)).map_err(|_| Failure::document())?;
    render_workbook(Sheets::Xlsx(workbook))
}

pub(super) fn spreadsheet(bytes: &[u8]) -> Outcome<String> {
    let workbook =
        open_workbook_auto_from_rs(Cursor::new(bytes)).map_err(|_| Failure::document())?;
    render_workbook(workbook)
}

fn render_workbook(mut workbook: Sheets<Cursor<&[u8]>>) -> Outcome<String> {
    let mut output = String::new();
    let mut calculated = None;
    for (index, sheet) in workbook.sheet_names().into_iter().enumerate() {
        add_line(&mut output, &format!("Sheet: {}", inline(&sheet)));
        let mut values: BTreeMap<u32, BTreeMap<u32, String>> = BTreeMap::new();
        let mut formulas: BTreeMap<u32, BTreeMap<u32, String>> = BTreeMap::new();
        let mut used = BTreeSet::new();
        excel::visit(
            &mut workbook,
            &sheet,
            SPREADSHEET_ROWS,
            |(row, column), value, formula| {
                if let Some(formula) = formula {
                    formulas
                        .entry(column)
                        .or_default()
                        .insert(row, formula.to_owned());
                    used.insert(column);
                }
                if !value.is_empty() {
                    let value = value.to_string();
                    if !value.is_empty() {
                        values.entry(row).or_default().insert(column, value);
                        used.insert(column);
                    }
                }
                Ok(())
            },
        )?;
        if !formulas.is_empty() {
            // Load all dependencies once, including cells outside the displayed range.
            let model = calculated.get_or_insert_with(|| excel::calculate(&mut workbook));
            for (&column, cells) in &formulas {
                for &row in cells.keys() {
                    let cached = values.entry(row).or_default().entry(column).or_default();
                    *cached =
                        excel::result(model.as_ref(), index as u32, &sheet, row, column, cached);
                }
            }
        }
        if let Some(&last) = used.last() {
            let columns: Vec<_> = if last < 32 {
                (0..=last).collect()
            } else {
                used.into_iter().collect()
            };
            add_line(&mut output, &grid_header(columns.iter().copied()));
            for (row, cells) in values {
                let cells = columns
                    .iter()
                    .map(|column| cells.get(column).map(String::as_str).unwrap_or(""));
                add_line(&mut output, &grid_row(row as usize + 1, cells));
            }
        }
        if !formulas.is_empty() {
            add_line(&mut output, "Formulas");
            for (column, cells) in formulas {
                let mut cells = cells.into_iter().peekable();
                while let Some((first, formula)) = cells.next() {
                    let mut last = first;
                    while let Some((next, candidate)) = cells.peek() {
                        if *next != last + 1
                            || !continues_formula(&formula, candidate, first, *next, column)
                        {
                            break;
                        }
                        last = *next;
                        cells.next();
                    }
                    let column_name = column_name(column);
                    let start = format!("{column_name}{}", first + 1);
                    let formula = if formula.starts_with('=') {
                        formula
                    } else {
                        format!("={formula}")
                    };
                    let expression = if formula.chars().any(char::is_control) {
                        serde_json::to_string(&formula).map_err(|_| Failure::document())?
                    } else {
                        formula
                    };
                    let line = if first == last {
                        format!("{start}: {expression}")
                    } else {
                        format!(
                            "{start}:{column_name}{} (fill down from {start}): {expression}",
                            last + 1
                        )
                    };
                    add_line(&mut output, &line);
                }
            }
        }
    }
    Ok(output)
}

pub(super) fn open_document(bytes: &[u8]) -> Outcome<String> {
    let mut archive = office_archive(bytes)?;
    let mut xml = String::new();
    archive
        .by_name("content.xml")
        .map_err(|_| Failure::document())?
        .read_to_string(&mut xml)
        .map_err(|_| Failure::document())?;
    open_document_text(&xml)
}

pub(super) fn microsoft_office(
    bytes: Vec<u8>,
    format: office_oxide::DocumentFormat,
) -> Outcome<String> {
    let document = office_oxide::Document::from_reader(Cursor::new(bytes), format)
        .map_err(|_| Failure::document())?;
    Ok(document.plain_text())
}

pub(super) fn rich_text(bytes: &[u8]) -> Outcome<String> {
    let input = read_text(bytes);
    let document =
        rtf_parser::RtfDocument::try_from(input.as_ref()).map_err(|_| Failure::document())?;
    Ok(document.get_text())
}

fn open_document_text(xml: &str) -> Outcome<String> {
    let mut reader = XmlReader::from_str(xml);
    let mut output = String::new();
    let mut depth = 0;
    loop {
        match reader.read_event().map_err(|_| Failure::document())? {
            Event::Start(node) if matches!(node.local_name().as_ref(), b"p" | b"h") => depth += 1,
            Event::End(node) if matches!(node.local_name().as_ref(), b"p" | b"h") => {
                depth -= 1;
                output.push('\n');
            }
            Event::Empty(node) | Event::Start(node) if depth > 0 => {
                match node.local_name().as_ref() {
                    b"tab" => output.push('\t'),
                    b"line-break" => output.push('\n'),
                    b"s" => {
                        let mut count = 1;
                        for attribute in node.attributes() {
                            let attribute = attribute.map_err(|_| Failure::document())?;
                            if attribute.key.local_name().as_ref() == b"c" {
                                count = std::str::from_utf8(&attribute.value)
                                    .ok()
                                    .and_then(|text| text.parse::<usize>().ok())
                                    .ok_or_else(Failure::document)?;
                            }
                        }
                        if count > MAX_ARCHIVE_BYTES.saturating_sub(output.len()) {
                            return Err(archive_limit());
                        }
                        output.extend(std::iter::repeat_n(' ', count));
                    }
                    _ => {}
                }
            }
            Event::CData(value) if depth > 0 => {
                output.push_str(&value.decode().map_err(|_| Failure::document())?);
            }
            Event::Text(value) if depth > 0 => {
                output.push_str(&value.decode().map_err(|_| Failure::document())?);
            }
            Event::GeneralRef(value) if depth > 0 => {
                if let Some(character) =
                    value.resolve_char_ref().map_err(|_| Failure::document())?
                {
                    output.push(character);
                } else if let Some(character) = quick_xml::escape::resolve_xml_entity(
                    value.decode().map_err(|_| Failure::document())?.as_ref(),
                ) {
                    output.push_str(character);
                }
            }
            Event::DocType(_) => return Err(Failure::document()),
            Event::Eof => return Ok(output),
            _ => {}
        }
    }
}

fn continues_formula(formula: &str, candidate: &str, from: u32, to: u32, column: u32) -> bool {
    // Excel structured and external references are kept verbatim.
    if formula.contains(['[', ']', '#', '@']) || formula == candidate {
        return false;
    }
    expand_shared_formula(formula, (from, column), (to, column))
        .is_ok_and(|expanded| expanded == candidate)
}

fn office_archive(bytes: &[u8]) -> Outcome<OfficeArchive<'_>> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(|_| Failure::document())?;
    if archive.len() > 2048 {
        return Err(archive_limit());
    }
    let mut bytes_total = 0;
    for index in 0..archive.len() {
        let file = archive.by_index(index).map_err(|_| Failure::document())?;
        let remaining = MAX_ARCHIVE_BYTES as u64 - bytes_total;
        if file.size() > remaining {
            return Err(archive_limit());
        }
        let expanded = io::copy(&mut file.take(remaining + 1), &mut io::sink())
            .map_err(|_| Failure::document())?;
        if expanded > remaining {
            return Err(archive_limit());
        }
        bytes_total += expanded;
    }
    Ok(archive)
}

fn grid_header(columns: impl Iterator<Item = u32>) -> String {
    std::iter::once("Row".to_owned())
        .chain(columns.map(column_name))
        .collect::<Vec<_>>()
        .join(" | ")
}

fn grid_row<'a>(row: usize, cells: impl Iterator<Item = &'a str>) -> String {
    std::iter::once(row.to_string())
        .chain(cells.map(inline))
        .collect::<Vec<_>>()
        .join(" | ")
}

fn inline(value: &str) -> String {
    if value
        .chars()
        .any(|character| character.is_control() || matches!(character, '|' | '\\' | '"'))
        || value.trim() != value
    {
        serde_json::to_string(value)
            .expect("a string serializes as JSON")
            .replace('|', "\\u007c")
    } else {
        value.to_owned()
    }
}

pub(super) fn column_name(column: u32) -> String {
    let mut index = column + 1;
    let mut letters = Vec::with_capacity(3);
    while index > 0 {
        let digit = (index - 1) % 26;
        letters.push(char::from(b'A' + digit as u8));
        index = (index - 1) / 26;
    }
    letters.into_iter().rev().collect()
}
