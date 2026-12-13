//! Recalculate workbook cells in the document worker without executing macros or fetching external workbooks.
use super::{Failure, Outcome, office::column_name};
use calamine::{Data, Reader, Sheets};
use ironcalc_base::{Model, cell::CellValue, types::CellType};
use std::io::Cursor;

type Workbook<'a> = Sheets<Cursor<&'a [u8]>>;

/// Stream sparse Excel XML. Binary workbooks keep formulas and cached values in separate ranges.
pub(super) fn visit(
    book: &mut Workbook<'_>,
    name: &str,
    rows: u32,
    mut cell: impl FnMut((u32, u32), &Data, Option<&str>) -> Outcome<()>,
) -> Outcome<()> {
    if let Sheets::Xlsx(xml) = book {
        let mut reader = xml
            .worksheet_cells_reader(name)
            .map_err(|_| Failure::document())?;
        while let Some(record) = reader
            .next_cell_with_formula()
            .map_err(|_| Failure::document())?
        {
            if record.pos.0 >= rows {
                break;
            }
            cell(
                record.pos,
                &Data::from(record.value),
                record.formula.as_deref(),
            )?;
        }
    } else {
        let values = book
            .worksheet_range(name)
            .map_err(|_| Failure::document())?;
        let formulas = book
            .worksheet_formula(name)
            .map_err(|_| Failure::document())?;
        let (top, left) = values.start().unwrap_or_default();
        for (row, col, value) in values.used_cells() {
            let pos = (top + row as u32, left + col as u32);
            if pos.0 >= rows {
                break;
            }
            if formulas.get_value(pos).is_none_or(String::is_empty) {
                cell(pos, value, None)?;
            }
        }
        let (top, left) = formulas.start().unwrap_or_default();
        for (row, col, formula) in formulas.used_cells() {
            let pos = (top + row as u32, left + col as u32);
            if pos.0 >= rows {
                break;
            }
            cell(
                pos,
                values.get_value(pos).unwrap_or(&Data::Empty),
                Some(formula),
            )?;
        }
    }
    Ok(())
}

/// Populate every sheet before evaluation. Never interpret literal text as a formula.
pub(super) fn calculate(book: &mut Workbook<'_>) -> Option<Model<'static>> {
    let names = book.sheet_names();
    let mut model = Model::new_empty("Workbook", "en", "UTC", "en").ok()?;
    model.rename_sheet_by_index(0, names.first()?).ok()?;
    for name in &names[1..] {
        model.add_sheet(name).ok()?;
    }
    for (index, name) in names.iter().enumerate() {
        let sheet = index as u32;
        visit(book, name, u32::MAX, |(row, col), value, formula| {
            let (r, c) = (row as i32 + 1, col as i32 + 1);
            if let Some(formula) = formula {
                let body = formula.strip_prefix('=').unwrap_or(formula);
                model.update_cell_with_formula(sheet, r, c, format!("={body}"))
            } else {
                match value {
                    Data::Empty => Ok(()),
                    Data::Int(n) => model.update_cell_with_number(sheet, r, c, *n as f64),
                    Data::Float(n) => model.update_cell_with_number(sheet, r, c, *n),
                    Data::Bool(b) => model.update_cell_with_bool(sheet, r, c, *b),
                    Data::DateTime(date) => {
                        model.update_cell_with_number(sheet, r, c, date.as_f64())
                    }
                    Data::String(s) => model.update_cell_with_text(sheet, r, c, s),
                    Data::DateTimeIso(_) | Data::DurationIso(_) | Data::Error(_) => {
                        model.set_user_input(sheet, r, c, value.to_string())
                    }
                }
            }
            .map_err(|_| Failure::document())
        })
        .ok()?;
    }
    model.evaluate();
    Some(model)
}

/// Retain the original cached value as explicitly unverified evidence on errors.
pub(super) fn result(
    model: Option<&Model<'_>>,
    sheet: u32,
    name: &str,
    row: u32,
    col: u32,
    cached: &str,
) -> String {
    let (r, c) = (row as i32 + 1, col as i32 + 1);
    let mut reason = String::from("recalculation unavailable");
    if let Some(model) = model {
        if model.get_cell_type(sheet, r, c) == Ok(CellType::ErrorValue) {
            if let Ok(error) = model.get_formatted_cell_value(sheet, r, c) {
                reason = error;
            }
        } else {
            match model.get_cell_value_by_index(sheet, r, c) {
                Ok(CellValue::Number(n)) if n.is_finite() => return n.to_string(),
                Ok(CellValue::Boolean(b)) => return b.to_string(),
                Ok(CellValue::String(s)) => return s,
                _ => reason = "missing result".into(),
            }
        }
    }
    let mut flag = format!(
        "[Unresolved formula {name}!{}{r}: {reason}]",
        column_name(col)
    );
    if !cached.is_empty() {
        flag.push_str(&format!(" [cached: {cached}]"));
    }
    flag
}
