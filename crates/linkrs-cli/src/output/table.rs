use crate::client::QueryResult;

fn value_to_string(val: &serde_json::Value, null_string: &str) -> String {
    match val {
        serde_json::Value::Null => null_string.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => s.to_string(),
        serde_json::Value::Array(arr) => {
            let items: Vec<String> = arr
                .iter()
                .map(|v| value_to_string(v, null_string))
                .collect();
            format!("[{}]", items.join(", "))
        }
        serde_json::Value::Object(obj) => {
            let items: Vec<String> = obj
                .iter()
                .map(|(k, v)| format!("{}: {}", k, value_to_string(v, null_string)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

fn row_values(
    result: &QueryResult,
    row: &std::collections::HashMap<String, serde_json::Value>,
    null_string: &str,
) -> Vec<String> {
    result
        .columns
        .iter()
        .map(|col| {
            row.get(col)
                .map(|v| value_to_string(v, null_string))
                .unwrap_or_else(|| null_string.to_string())
        })
        .collect()
}

/// Approximate terminal display width. East Asian wide characters count as
/// two columns so truncation estimates stay reasonable without new deps.
pub fn display_width(text: &str) -> usize {
    text.chars()
        .map(|ch| {
            if matches!(ch,
                '\u{1100}'..='\u{115F}'
                | '\u{2E80}'..='\u{303E}'
                | '\u{3041}'..='\u{33FF}'
                | '\u{3400}'..='\u{4DBF}'
                | '\u{4E00}'..='\u{9FFF}'
                | '\u{A000}'..='\u{A4CF}'
                | '\u{AC00}'..='\u{D7AF}'
                | '\u{F900}'..='\u{FAFF}'
                | '\u{FE30}'..='\u{FE4F}'
                | '\u{FF00}'..='\u{FF60}'
                | '\u{FFE0}'..='\u{FFE6}'
                | '\u{1F300}'..='\u{1FAFF}'
                | '\u{20000}'..='\u{3FFFD}'
            ) {
                2
            } else {
                1
            }
        })
        .sum()
}

pub fn terminal_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|raw| raw.parse::<usize>().ok())
        .filter(|width| *width > 0)
        .unwrap_or(80)
}

fn estimate_column_widths(result: &QueryResult, null_string: &str, cap: usize) -> Vec<usize> {
    result
        .columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let mut width = display_width(column);
            for row in &result.rows {
                let value = row
                    .get(column)
                    .map(|v| value_to_string(v, null_string))
                    .unwrap_or_else(|| null_string.to_string());
                width = width.max(display_width(&value));
                if width >= cap {
                    break;
                }
            }
            width
                .min(cap)
                .max(display_width(&result.columns[index]).min(cap))
        })
        .collect()
}

/// Choose visible columns under a width goal, always keeping the first and
/// last column and dropping from the middle outward when over budget.
fn visible_columns(widths: &[usize], goal: usize) -> (Vec<usize>, bool) {
    if widths.is_empty() {
        return (Vec::new(), false);
    }
    if widths.len() <= 2 {
        return ((0..widths.len()).collect(), false);
    }
    let total: usize = widths.iter().sum::<usize>() + widths.len() + 1;
    if total <= goal {
        return ((0..widths.len()).collect(), false);
    }
    let mut kept = vec![0, widths.len() - 1];
    let mut used = widths[0] + widths[widths.len() - 1] + 3 + 1;
    let mut left = 1;
    let mut right = widths.len() - 2;
    let mut turn_left = true;
    while left <= right {
        let candidate = if turn_left { left } else { right };
        if used + widths[candidate] + 1 + 5 <= goal {
            kept.push(candidate);
            used += widths[candidate] + 1;
            if turn_left {
                left += 1;
            } else {
                right = right.saturating_sub(1);
            }
        } else if turn_left {
            turn_left = false;
            continue;
        } else {
            break;
        }
        turn_left = !turn_left;
        if left > right {
            break;
        }
    }
    kept.sort_unstable();
    kept.dedup();
    let truncated = kept.len() < widths.len();
    (kept, truncated)
}

fn render_table(columns: &[String], rows: &[Vec<String>], footer: &str) -> String {
    let mut builder = tabled::builder::Builder::default();
    builder.push_record(columns.iter().map(|c| c.as_str()).collect::<Vec<_>>());
    for row in rows {
        builder.push_record(row);
    }
    let mut table = builder.build();
    table.with(tabled::settings::Style::rounded());
    if footer.is_empty() {
        table.to_string()
    } else {
        format!("{}\n\n{}", table, footer)
    }
}

fn omission_row(width: usize) -> Vec<String> {
    vec!["\u{2026}".to_string(); width]
}

fn sampled_rows(
    result: &QueryResult,
    null_string: &str,
    max_rows: usize,
) -> (Vec<Vec<String>>, bool) {
    if max_rows == 0 || result.rows.len() <= max_rows {
        let rows = result
            .rows
            .iter()
            .map(|row| row_values(result, row, null_string))
            .collect();
        return (rows, false);
    }
    let first_count = max_rows / 2 + max_rows % 2;
    let last_count = max_rows / 2;
    let mut rows = Vec::with_capacity(max_rows + 1);
    for row in result.rows.iter().take(first_count) {
        rows.push(row_values(result, row, null_string));
    }
    rows.push(omission_row(result.columns.len()));
    let skip = result.rows.len().saturating_sub(last_count);
    for row in result.rows.iter().skip(skip) {
        rows.push(row_values(result, row, null_string));
    }
    (rows, true)
}

pub fn format_table(result: &QueryResult, null_string: &str) -> String {
    format_table_paged(result, null_string, usize::MAX, 0)
}

pub fn format_table_paged(
    result: &QueryResult,
    null_string: &str,
    max_rows: usize,
    max_width: u32,
) -> String {
    if result.columns.is_empty() && result.rows.is_empty() {
        return "(0 rows)".to_string();
    }
    if result.rows.is_empty() {
        let mut output = String::new();
        for col in &result.columns {
            if !output.is_empty() {
                output.push_str(" | ");
            }
            output.push_str(col);
        }
        output.push_str("\n(0 rows)");
        return output;
    }

    let (rows, row_truncated) = sampled_rows(result, null_string, max_rows);
    let goal = if max_width > 0 {
        max_width as usize
    } else {
        terminal_width()
    };
    let widths = estimate_column_widths(result, null_string, 60);
    let (visible, col_truncated) = if goal > 0 {
        visible_columns(&widths, goal)
    } else {
        ((0..result.columns.len()).collect(), false)
    };

    let shown_columns: Vec<String> = if col_truncated {
        let mut names: Vec<String> = visible.iter().map(|i| result.columns[*i].clone()).collect();
        names.insert(
            visible.iter().position(|i| *i > 0).unwrap_or(names.len()),
            "\u{2026}".to_string(),
        );
        names
    } else {
        result.columns.clone()
    };
    let shown_rows: Vec<Vec<String>> = if col_truncated {
        let insert_at = visible.iter().position(|i| *i > 0).unwrap_or(visible.len());
        rows.into_iter()
            .map(|row| {
                let mut kept: Vec<String> = visible.iter().map(|i| row[*i].clone()).collect();
                kept.insert(insert_at, "\u{2026}".to_string());
                kept
            })
            .collect()
    } else {
        rows
    };

    let total_rows = result.row_count.max(result.rows.len());
    let footer = match (row_truncated, col_truncated) {
        (true, true) => format!(
            "({} rows, {} shown; {} columns, {} shown)",
            total_rows,
            max_rows,
            result.columns.len(),
            shown_columns.len().saturating_sub(1)
        ),
        (true, false) => format!("({} rows, {} shown)", total_rows, max_rows),
        (false, true) => format!(
            "({} rows; {} columns, {} shown)",
            total_rows,
            result.columns.len(),
            shown_columns.len().saturating_sub(1)
        ),
        (false, false) => format!("({} rows)", total_rows),
    };
    render_table(&shown_columns, &shown_rows, &footer)
}

pub fn format_vertical(result: &QueryResult, null_string: &str) -> String {
    if result.rows.is_empty() {
        return "(0 rows)".to_string();
    }

    let mut output = String::new();

    for (i, row) in result.rows.iter().enumerate() {
        output.push_str(&format!("-[ RECORD {} ]-\n", i + 1));
        for col in &result.columns {
            let value = row
                .get(col)
                .map(|v| value_to_string(v, null_string))
                .unwrap_or_else(|| null_string.to_string());
            output.push_str(&format!("{:20} | {}\n", col, value));
        }
    }

    output.push_str(&format!("\n({} rows)", result.row_count));
    output
}

fn markdown_escape_cell(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '|' => out.push_str("\\|"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn format_markdown(result: &QueryResult, null_string: &str) -> String {
    format_markdown_paged(result, null_string, usize::MAX)
}

pub fn format_markdown_paged(result: &QueryResult, null_string: &str, max_rows: usize) -> String {
    if result.columns.is_empty() {
        return "(0 rows)".to_string();
    }
    let mut output = String::new();
    output.push('|');
    for column in &result.columns {
        output.push_str(&format!(" {} |", markdown_escape_cell(column)));
    }
    output.push('\n');
    output.push('|');
    for _ in &result.columns {
        output.push_str("---|");
    }
    output.push('\n');

    let (rows, truncated) = sampled_rows(result, null_string, max_rows);
    for row in &rows {
        output.push('|');
        for value in row {
            output.push_str(&format!(" {} |", markdown_escape_cell(value)));
        }
        output.push('\n');
    }
    if truncated {
        output.push_str(&format!("({} rows, {} shown)", result.rows.len(), max_rows));
    } else {
        output.push_str(&format!("({} rows)", result.rows.len()));
    }
    output
}

pub fn format_line(result: &QueryResult, null_string: &str) -> String {
    if result.rows.is_empty() {
        return "(0 rows)".to_string();
    }
    let mut output = String::new();
    for row in &result.rows {
        for column in &result.columns {
            let value = row
                .get(column)
                .map(|v| value_to_string(v, null_string))
                .unwrap_or_else(|| null_string.to_string());
            output.push_str(&format!("{} = {}\n", column, value));
        }
        output.push('\n');
    }
    output.push_str(&format!("({} rows)", result.row_count));
    output
}

fn utf8_len(text: &str) -> usize {
    text.chars().count()
}

fn utf8_truncate(text: &str, max_chars: usize) -> (String, usize) {
    let total = utf8_len(text);
    if total <= max_chars {
        return (text.to_string(), 0);
    }
    let kept: String = text.chars().take(max_chars).collect();
    (kept, total - max_chars)
}

fn fnv1a(bytes: &[u8], mut hash: u64) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(1099511628211);
    }
    hash
}

fn hash_hex(hash: u64) -> String {
    format!("{:016x}", hash)
}

/// Compact Markdown rendering for machine consumers. Mirrors the reference
/// shell sampling rules: capped results show the first and last twenty rows
/// around an omission marker plus an order independent result hash.
pub fn format_agent_markdown(
    result: &QueryResult,
    null_string: &str,
    column_types: &[String],
    max_rows: i64,
    max_bytes: i64,
    max_cell: i64,
) -> String {
    if result.columns.is_empty() {
        return "(0 rows)".to_string();
    }
    let show_types = column_types.len() == result.columns.len();
    let total = result.rows.len() as u64;
    let mut output = String::new();
    output.push('|');
    for (index, column) in result.columns.iter().enumerate() {
        if show_types {
            output.push_str(&format!(
                " {}:{} |",
                markdown_escape_cell(column),
                markdown_escape_cell(&column_types[index])
            ));
        } else {
            output.push_str(&format!(" {} |", markdown_escape_cell(column)));
        }
    }
    output.push('\n');
    output.push('|');
    for _ in &result.columns {
        output.push_str("---|");
    }
    output.push('\n');

    let render_cell = |value: &serde_json::Value| -> (String, u64) {
        match value {
            serde_json::Value::Null => (
                "\u{0}NULL".to_string(),
                fnv1a(b"\x00NULL", 1469598103934665603),
            ),
            _ => {
                let raw = value_to_string(value, null_string);
                let mut text = raw.clone();
                if max_cell > 0 && utf8_len(&raw) > max_cell as usize {
                    let (kept, omitted) = utf8_truncate(&raw, max_cell as usize);
                    text = format!("{}\u{2026}(+{} chars)", kept, omitted);
                }
                let mut hash = fnv1a(b"\x01", 1469598103934665603);
                hash = fnv1a(text.as_bytes(), hash);
                (markdown_escape_cell(&text), hash)
            }
        }
    };

    let mut texts: Vec<String> = Vec::new();
    let mut rendered_bytes: u64 = 0;
    let mut total_hash: u64 = 0;
    for row in &result.rows {
        let mut text = String::from("|");
        let mut row_hash = 1469598103934665603u64;
        for column in &result.columns {
            match row.get(column) {
                None | Some(serde_json::Value::Null) => {
                    row_hash = fnv1a(b"\x00NULL", row_hash);
                    text.push_str(&format!(" {} |", markdown_escape_cell(null_string)));
                }
                Some(value) => {
                    let (cell, cell_hash) = render_cell(value);
                    row_hash ^= cell_hash;
                    text.push_str(&format!(" {} |", cell));
                }
            }
        }
        let cols = result.columns.len() as u64;
        row_hash = fnv1a(&cols.to_le_bytes(), row_hash);
        total_hash ^= row_hash;
        rendered_bytes += text.len() as u64 + 1;
        texts.push(text);
    }

    let rows_limited = max_rows > 0 && total > max_rows as u64;
    let bytes_limited = max_bytes > 0 && rendered_bytes > max_bytes as u64;
    let capped = rows_limited || bytes_limited;
    let sampled = capped && total > 40;

    if !sampled {
        for row_text in &texts {
            output.push_str(row_text);
            output.push('\n');
        }
    } else {
        for row_text in texts.iter().take(20) {
            output.push_str(row_text);
            output.push('\n');
        }
        let mut marker = format!("| \u{2026} {} rows omitted \u{2026} |", total - 40);
        for _ in 1..result.columns.len() {
            marker.push_str(" |");
        }
        output.push_str(&marker);
        output.push('\n');
        for row_text in texts.iter().skip(texts.len().saturating_sub(20)) {
            output.push_str(row_text);
            output.push('\n');
        }
    }

    let hash = hash_hex(if total_hash == 0 {
        1469598103934665603
    } else {
        total_hash
    });
    if sampled {
        let hint = if rows_limited {
            ".maxrows 0"
        } else {
            ".maxbytes 0"
        };
        output.push_str(&format!(
            "first 20 and last 20 of {} rows ({} for all), hash {}",
            total, hint, hash
        ));
    } else if capped {
        let hint = if rows_limited {
            ".maxrows 0"
        } else {
            ".maxbytes 0"
        };
        output.push_str(&format!(
            "{} rows (capped; {} for all), hash {}",
            total, hint, hash
        ));
    } else if total == 0 {
        output.push_str(&format!("empty result, hash {}", hash));
    } else if total >= 10 {
        output.push_str(&format!("{} rows, hash {}", total, hash));
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn sample_result(count: usize) -> QueryResult {
        let columns = vec!["id".to_string(), "name".to_string()];
        let rows = (0..count)
            .map(|i| {
                HashMap::from([
                    ("id".to_string(), serde_json::json!(i)),
                    ("name".to_string(), serde_json::json!(format!("n{}", i))),
                ])
            })
            .collect();
        QueryResult {
            columns,
            rows,
            row_count: count,
            execution_time_ms: 0,
            rows_scanned: 0,
            trace_id: None,
            error: None,
            column_types: vec!["BIGINT".to_string(), "STRING".to_string()],
        }
    }

    #[test]
    fn row_truncation_reports_shown_counts() {
        let result = sample_result(21);
        let output = format_table_paged(&result, "NULL", 20, 0);
        assert!(output.contains("(21 rows, 20 shown)"));
        assert!(output.contains("\u{2026}"));
    }

    #[test]
    fn agent_sampling_reports_hash() {
        let result = sample_result(50);
        let output = format_agent_markdown(&result, "NULL", &result.column_types, 10, 100000, 500);
        assert!(output.contains("rows omitted"));
        assert!(output.contains("hash "));
    }

    #[test]
    fn agent_header_carries_column_types() {
        let result = sample_result(2);
        let output = format_agent_markdown(&result, "NULL", &result.column_types, 0, -1, 500);
        assert!(output.contains("| id:BIGINT | name:STRING |"));
    }

    #[test]
    fn agent_header_falls_back_without_types() {
        let mut result = sample_result(2);
        result.column_types.clear();
        let output = format_agent_markdown(&result, "NULL", &result.column_types, 0, -1, 500);
        assert!(output.contains("| id | name |"));
    }

    #[test]
    fn agent_hash_is_order_independent() {
        let forward = sample_result(12);
        let mut reversed = forward.clone();
        reversed.rows.reverse();
        let left = format_agent_markdown(&forward, "NULL", &forward.column_types, 0, -1, 500);
        let right = format_agent_markdown(&reversed, "NULL", &reversed.column_types, 0, -1, 500);
        let hash_of = |text: &str| {
            text.lines()
                .rev()
                .find_map(|line| line.split("hash ").nth(1).map(str::to_string))
                .unwrap_or_default()
        };
        assert_eq!(hash_of(&left), hash_of(&right));
        assert!(!hash_of(&left).is_empty());
    }
}
