use crate::client::QueryResult;

pub fn format_csv(result: &QueryResult, null_string: &str) -> String {
    format_with_delimiter(result, null_string, ',')
}

pub fn format_tsv(result: &QueryResult, null_string: &str) -> String {
    format_with_delimiter(result, null_string, '\t')
}

pub fn format_list(result: &QueryResult, null_string: &str) -> String {
    format_with_delimiter(result, null_string, '|')
}

pub fn format_with_delimiter(result: &QueryResult, null_string: &str, delimiter: char) -> String {
    let mut output = String::new();

    output.push_str(&result.columns.join(&delimiter.to_string()));
    output.push('\n');

    for row in &result.rows {
        let values: Vec<String> = result
            .columns
            .iter()
            .map(|col| {
                let val = row.get(col);
                match val {
                    Some(serde_json::Value::Null) | None => null_string.to_string(),
                    Some(serde_json::Value::String(s)) => {
                        if s.contains(delimiter)
                            || s.contains('"')
                            || s.contains('\n')
                            || s.contains('\r')
                        {
                            format!("\"{}\"", s.replace('"', "\"\""))
                        } else {
                            s.clone()
                        }
                    }
                    Some(v) => v.to_string(),
                }
            })
            .collect();
        output.push_str(&values.join(&delimiter.to_string()));
        output.push('\n');
    }

    output
}
