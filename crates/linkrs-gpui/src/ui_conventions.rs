//! UI conventions enforced by tests instead of review.
//!
//! The shared design tokens keep colours and metrics in sync across clients,
//! but nothing stops a view from hand-writing a lookalike: a hex colour
//! literal, a raw `rgba(`/`hsla(` call, or a font size outside the type
//! ladder. The web studio has `check:ui` for the same reason; this module is
//! the desktop counterpart.

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    /// Type sizes used by the views. The set mirrors the shared ladder plus
    /// the compact metadata sizes already rendered by the desktop chrome.
    const ALLOWED_TEXT_SIZES: &[u32] = &[11, 12, 13, 14, 16, 18, 20, 24];

    fn source_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                source_files(&path, out);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    fn is_hex_digit(byte: u8) -> bool {
        byte.is_ascii_hexdigit()
    }

    /// Find `#rrggbb` / `#rrggbbaa` colour literals.
    fn hex_color_literal(line: &str) -> Option<String> {
        let bytes = line.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'#' {
                let hex_len = bytes[index + 1..]
                    .iter()
                    .take_while(|byte| is_hex_digit(**byte))
                    .count();
                if hex_len == 6 || hex_len == 8 {
                    let end = (index + 1 + hex_len).min(line.len());
                    return Some(line[index..end].to_string());
                }
            }
            index += 1;
        }
        None
    }

    /// Collect every `text_size(px(<n>))` value in the file.
    fn text_size_literals(source: &str) -> Vec<u32> {
        let mut sizes = Vec::new();
        let mut rest = source;
        while let Some(start) = rest.find("text_size(px(") {
            let tail = &rest[start + "text_size(px(".len()..];
            let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(size) = digits.parse::<u32>() {
                sizes.push(size);
            }
            rest = tail;
        }
        sizes
    }

    fn assert_clean(dir: &Path) {
        let mut files = Vec::new();
        source_files(dir, &mut files);
        assert!(
            !files.is_empty(),
            "no sources found under {}",
            dir.display()
        );
        let mut problems = Vec::new();
        for file in files {
            let source = std::fs::read_to_string(&file).expect("source file reads");
            let rel = file
                .strip_prefix(env!("CARGO_MANIFEST_DIR"))
                .unwrap_or(&file);
            for (index, line) in source.lines().enumerate() {
                let where_ = format!("{}:{}", rel.display(), index + 1);
                if line.trim_start().starts_with("//") {
                    continue;
                }
                if let Some(literal) = hex_color_literal(line) {
                    problems.push(format!("{where_}: hex colour literal {literal}"));
                }
                if line.contains("rgba(") || line.contains("hsla(") {
                    problems.push(format!("{where_}: raw colour function in view"));
                }
            }
            for size in text_size_literals(&source) {
                if !ALLOWED_TEXT_SIZES.contains(&size) {
                    problems.push(format!("{}: off-ladder text size {size}px", rel.display()));
                }
            }
        }
        assert!(
            problems.is_empty(),
            "UI convention violations:\n{}",
            problems.join("\n")
        );
    }

    fn manifest_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    #[test]
    fn views_and_components_use_design_tokens() {
        assert_clean(&manifest_dir().join("src/views"));
        assert_clean(&manifest_dir().join("src/components"));
    }

    #[test]
    fn doc_panels_use_the_shared_page_frame() {
        const DOC_VIEWS: &[&str] = &[
            "overview",
            "monitoring",
            "batch",
            "transfer",
            "transactions",
            "users",
            "sessions",
            "config",
            "sync",
            "migration",
            "functions",
            "fulltext",
            "vector",
        ];
        for view in DOC_VIEWS {
            let path = manifest_dir().join("src/views").join(format!("{view}.rs"));
            let source = std::fs::read_to_string(&path).expect("doc view source reads");
            assert!(
                source.contains("page_body") || source.contains("PAGE_PAD_X"),
                "{view}.rs must use the shared page frame or page padding"
            );
        }
    }

    #[test]
    fn theme_reads_desktop_metrics_from_tokens() {
        let source = std::fs::read_to_string(manifest_dir().join("src/theme.rs"))
            .expect("theme source reads");
        assert!(
            !source.contains("px(13.)"),
            "mono font size must come from design tokens"
        );
        assert!(
            !source.contains("px(384.)"),
            "notification width must come from design tokens"
        );
    }
}
