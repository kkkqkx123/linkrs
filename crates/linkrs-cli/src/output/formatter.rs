use std::str::FromStr;

use crate::client::QueryResult;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OutputFormat {
    Table,
    Vertical,
    CSV,
    TSV,
    JSON,
    JSONLines,
    Markdown,
    Line,
    List,
    Trash,
    HTML,
}

impl FromStr for OutputFormat {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "table" => Ok(OutputFormat::Table),
            "vertical" | "expanded" => Ok(OutputFormat::Vertical),
            "csv" => Ok(OutputFormat::CSV),
            "tsv" => Ok(OutputFormat::TSV),
            "json" => Ok(OutputFormat::JSON),
            "jsonlines" | "jsonl" => Ok(OutputFormat::JSONLines),
            "markdown" | "md" => Ok(OutputFormat::Markdown),
            "line" => Ok(OutputFormat::Line),
            "list" => Ok(OutputFormat::List),
            "trash" | "none" => Ok(OutputFormat::Trash),
            "html" => Ok(OutputFormat::HTML),
            other => Err(format!("Unknown output format: {}", other)),
        }
    }
}

impl OutputFormat {
    pub fn parse(s: &str) -> Option<Self> {
        s.parse().ok()
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            OutputFormat::Table => "table",
            OutputFormat::Vertical => "vertical",
            OutputFormat::CSV => "csv",
            OutputFormat::TSV => "tsv",
            OutputFormat::JSON => "json",
            OutputFormat::JSONLines => "jsonlines",
            OutputFormat::Markdown => "markdown",
            OutputFormat::Line => "line",
            OutputFormat::List => "list",
            OutputFormat::Trash => "trash",
            OutputFormat::HTML => "html",
        }
    }

    pub fn is_table_like(&self) -> bool {
        matches!(self, OutputFormat::Table | OutputFormat::Markdown)
    }
}

pub struct OutputFormatter {
    format: OutputFormat,
    format_explicit: bool,
    timing_enabled: bool,
    null_string: String,
    max_rows: usize,
    max_width: u32,
    agent_mode: bool,
    agent_max_rows: i64,
    agent_max_bytes: i64,
    agent_max_cell: i64,
}

impl Default for OutputFormatter {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputFormatter {
    pub fn new() -> Self {
        Self {
            format: OutputFormat::Table,
            format_explicit: false,
            timing_enabled: false,
            null_string: "NULL".to_string(),
            max_rows: 20,
            max_width: 0,
            agent_mode: false,
            agent_max_rows: 1000,
            agent_max_bytes: 10000,
            agent_max_cell: 500,
        }
    }

    pub fn set_format(&mut self, format: OutputFormat) {
        self.format = format;
    }

    /// User chosen format through the command line or a meta command.
    /// Explicit choices win over automatic agent rendering.
    pub fn set_format_explicit(&mut self, format: OutputFormat) {
        self.format = format;
        self.format_explicit = true;
    }

    pub fn format_is_explicit(&self) -> bool {
        self.format_explicit
    }

    pub fn set_null_string(&mut self, text: String) {
        self.null_string = text;
    }

    pub fn null_string(&self) -> &str {
        &self.null_string
    }

    pub fn format(&self) -> OutputFormat {
        self.format
    }
    pub fn set_timing(&mut self, enabled: bool) {
        self.timing_enabled = enabled;
    }

    pub fn timing_enabled(&self) -> bool {
        self.timing_enabled
    }

    pub fn set_max_rows(&mut self, max_rows: usize) {
        self.max_rows = max_rows;
    }

    pub fn max_rows(&self) -> usize {
        self.max_rows
    }

    pub fn set_max_width(&mut self, max_width: u32) {
        self.max_width = max_width;
    }

    pub fn max_width(&self) -> u32 {
        self.max_width
    }

    pub fn set_agent_mode(&mut self, enabled: bool) {
        self.agent_mode = enabled;
    }

    pub fn agent_mode(&self) -> bool {
        self.agent_mode
    }

    pub fn set_agent_max_rows(&mut self, value: i64) {
        self.agent_max_rows = value;
    }

    pub fn agent_max_rows(&self) -> i64 {
        self.agent_max_rows
    }

    pub fn set_agent_max_bytes(&mut self, value: i64) {
        self.agent_max_bytes = value;
    }

    pub fn agent_max_bytes(&self) -> i64 {
        self.agent_max_bytes
    }

    pub fn set_agent_max_cell(&mut self, value: i64) {
        self.agent_max_cell = value;
    }

    pub fn agent_max_cell(&self) -> i64 {
        self.agent_max_cell
    }

    pub fn agent_status(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "agent: {}\n",
            if self.agent_mode { "on" } else { "off" }
        ));
        out.push_str(&format!(
            "stats: {}\n",
            if self.timing_enabled { "on" } else { "off" }
        ));
        out.push_str(&format!(
            "max_rows: {}, max_width: {}\n",
            self.max_rows, self.max_width
        ));
        out.push_str(&format!(
            "maxrows: {}, maxbytes: {}, maxcellwidth: {} (0/-1 = unlimited)",
            self.agent_max_rows, self.agent_max_bytes, self.agent_max_cell
        ));
        out
    }

    /// Render a result set as a standalone HTML document. Cell values are
    /// escaped so data containing markup cannot break the generated table.
    fn format_html(result: &QueryResult, null_string: &str) -> String {
        fn escape(value: &str) -> String {
            value
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
                .replace('\'', "&#39;")
        }

        let mut html = String::from(concat!(
            "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\">\n",
            "<title>Linkrs query result</title>\n",
            "<style>table{border-collapse:collapse;margin:1rem 0}\n",
            "th,td{border:1px solid #ccc;padding:.35rem .6rem;text-align:left}\n",
            "th{background:#f5f5f5}em{color:#888}</style>\n",
            "</head><body>\n<table>\n<thead><tr>"
        ));

        for column in &result.columns {
            html.push_str("<th>");
            html.push_str(&escape(column));
            html.push_str("</th>");
        }
        html.push_str("</tr></thead>\n<tbody>\n");

        for row in &result.rows {
            html.push_str("<tr>");
            for column in &result.columns {
                html.push_str("<td>");
                match row.get(column) {
                    None | Some(serde_json::Value::Null) => {
                        html.push_str("<em>");
                        html.push_str(&escape(null_string));
                        html.push_str("</em>");
                    }
                    Some(serde_json::Value::String(value)) => html.push_str(&escape(value)),
                    Some(value) => html.push_str(&escape(&value.to_string())),
                }
                html.push_str("</td>");
            }
            html.push_str("</tr>\n");
        }

        html.push_str("</tbody>\n</table>\n<p>");
        html.push_str(&result.row_count.to_string());
        html.push_str(" rows</p>\n</body></html>");
        html
    }

    fn render_result(&self, result: &QueryResult) -> String {
        if self.agent_mode && !self.format_explicit && self.format.is_table_like() {
            return crate::output::table::format_agent_markdown(
                result,
                &self.null_string,
                &result.column_types,
                self.agent_max_rows,
                self.agent_max_bytes,
                self.agent_max_cell,
            );
        }
        match self.format {
            OutputFormat::Table => crate::output::table::format_table_paged(
                result,
                &self.null_string,
                self.max_rows,
                self.max_width,
            ),
            OutputFormat::Markdown => crate::output::table::format_markdown_paged(
                result,
                &self.null_string,
                self.max_rows,
            ),
            OutputFormat::Vertical => {
                crate::output::table::format_vertical(result, &self.null_string)
            }
            OutputFormat::CSV => crate::output::csv::format_csv(result, &self.null_string),
            OutputFormat::TSV => crate::output::csv::format_tsv(result, &self.null_string),
            OutputFormat::List => crate::output::csv::format_list(result, &self.null_string),
            OutputFormat::JSON => crate::output::json::format_json(result),
            OutputFormat::JSONLines => crate::output::json::format_jsonlines(result),
            OutputFormat::Line => crate::output::table::format_line(result, &self.null_string),
            OutputFormat::Trash => String::new(),
            OutputFormat::HTML => Self::format_html(result, &self.null_string),
        }
    }

    pub fn format_result(&self, result: &QueryResult) -> String {
        let formatted = self.render_result(result);

        let mut output = formatted;

        if self.timing_enabled && result.execution_time_ms > 0 {
            output.push_str(&format!("\nExecution time: {}ms", result.execution_time_ms));
        }

        output
    }

    pub fn format_error(&self, message: &str) -> String {
        use colored::Colorize;
        format!("{}: {}", "ERROR".red().bold(), message)
    }

    /// Machine readable single line error for agent consumers.
    pub fn format_error_json(&self, error_type: &str, message: &str) -> String {
        fn escape(value: &str) -> String {
            let mut out = String::with_capacity(value.len());
            for ch in value.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    _ if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
                    _ => out.push(ch),
                }
            }
            out
        }
        format!(
            "{{\"exception_type\": \"{}\", \"exception_message\": \"{}\"}}",
            escape(error_type),
            escape(message)
        )
    }

    pub fn format_info(&self, message: &str) -> String {
        message.to_string()
    }

    pub fn format_spaces(&self, spaces: &[crate::client::SpaceInfo]) -> String {
        if spaces.is_empty() {
            return "(0 spaces)".to_string();
        }

        let mut builder = tabled::builder::Builder::default();
        builder.push_record(["ID", "Name", "VID Type", "Comment"]);

        for space in spaces {
            builder.push_record([
                space.id.to_string(),
                space.name.clone(),
                space.vid_type.clone(),
                space.comment.clone().unwrap_or_default(),
            ]);
        }

        let mut table = builder.build();
        table.with(tabled::settings::Style::rounded());

        format!("{}\n\n({} spaces)", table, spaces.len())
    }

    pub fn format_tags(&self, tags: &[crate::client::TagInfo]) -> String {
        if tags.is_empty() {
            return "(0 tags)".to_string();
        }

        let mut builder = tabled::builder::Builder::default();
        builder.push_record(["Tag Name", "Fields"]);

        for tag in tags {
            builder.push_record([tag.name.clone(), tag.fields.len().to_string()]);
        }

        let mut table = builder.build();
        table.with(tabled::settings::Style::rounded());

        format!("{}\n\n({} tags)", table, tags.len())
    }

    pub fn format_edge_types(&self, edge_types: &[crate::client::EdgeTypeInfo]) -> String {
        if edge_types.is_empty() {
            return "(0 edge types)".to_string();
        }

        let mut builder = tabled::builder::Builder::default();
        builder.push_record(["Edge Type", "Fields"]);

        for et in edge_types {
            builder.push_record([et.name.clone(), et.fields.len().to_string()]);
        }

        let mut table = builder.build();
        table.with(tabled::settings::Style::rounded());

        format!("{}\n\n({} edge types)", table, edge_types.len())
    }

    pub fn format_functions(&self, functions: &[String]) -> String {
        if functions.is_empty() {
            return "(0 functions)".to_string();
        }

        let mut builder = tabled::builder::Builder::default();
        builder.push_record(["Function Name"]);

        for name in functions {
            builder.push_record([name.clone()]);
        }

        let mut table = builder.build();
        table.with(tabled::settings::Style::rounded());

        format!("{}\n\n({} functions)", table, functions.len())
    }

    pub fn format_describe_tag(&self, tag: &crate::client::TagInfo) -> String {
        let mut output = format!("Tag: {}\n", tag.name);

        if tag.fields.is_empty() {
            output.push_str("(no fields)");
            return output;
        }

        let mut builder = tabled::builder::Builder::default();
        builder.push_record(["Field Name", "Type", "Nullable", "Default"]);

        for f in &tag.fields {
            builder.push_record([
                f.name.clone(),
                f.data_type.clone(),
                if f.nullable { "YES" } else { "NO" }.to_string(),
                f.default_value.clone().unwrap_or_else(|| "-".to_string()),
            ]);
        }

        let mut table = builder.build();
        table.with(tabled::settings::Style::rounded());

        output.push_str(&table.to_string());
        output
    }

    pub fn format_describe_edge(&self, edge: &crate::client::EdgeTypeInfo) -> String {
        let mut output = format!("Edge Type: {}\n", edge.name);

        if edge.fields.is_empty() {
            output.push_str("(no fields)");
            return output;
        }

        let mut builder = tabled::builder::Builder::default();
        builder.push_record(["Field Name", "Type", "Nullable", "Default"]);

        for f in &edge.fields {
            builder.push_record([
                f.name.clone(),
                f.data_type.clone(),
                if f.nullable { "YES" } else { "NO" }.to_string(),
                f.default_value.clone().unwrap_or_else(|| "-".to_string()),
            ]);
        }

        let mut table = builder.build();
        table.with(tabled::settings::Style::rounded());

        output.push_str(&table.to_string());
        output
    }
}
