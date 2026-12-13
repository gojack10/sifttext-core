use crate::{
    lean_render::{cell, scalar},
    outline_rows::PATH_TEMPLATE,
};
use serde_json::{Map, Value};

// Full outline rows have fixed columns so each row has the same token cost
// wherever it appears. Optional fields are always keyed.
const FULL_OUTLINE_FIELDS: [&str; 7] =
    ["children", "depth", "id", "kind", "micro_summary", "name", "status"];

pub(crate) fn full_outline_header(version: &str, rows: i64) -> String {
    let version = scalar(&Value::from(version)).expect("version is a LEAN scalar");
    format!(
        "coverage:full\npath_template:{}\nversion:{version}\nrows[{rows}]:{}\t~\n",
        PATH_TEMPLATE,
        FULL_OUTLINE_FIELDS.join("\t")
    )
}

pub(crate) fn write_full_outline_row(
    row: &Map<String, Value>,
    text: &mut String,
) -> Result<(), String> {
    text.push_str("  ");
    for (index, key) in FULL_OUTLINE_FIELDS.iter().enumerate() {
        if index > 0 {
            text.push('\t');
        }
        text.push_str(&cell(row.get(*key).ok_or("missing full outline column")?)?);
    }
    for (key, value) in row
        .iter()
        .filter(|(key, _)| !FULL_OUTLINE_FIELDS.contains(&key.as_str()))
    {
        text.push('\t');
        text.push_str(key);
        text.push(':');
        text.push_str(&cell(value)?);
    }
    text.push('\n');
    Ok(())
}
