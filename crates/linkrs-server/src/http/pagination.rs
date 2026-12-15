//! Windowing helpers shared by list endpoints.
//!
//! List endpoints accept an optional `limit` / `offset` pair. A missing `limit`
//! means "return everything", which keeps parameter-less callers (CLI, desktop
//! client) working unchanged, while `offset` alone still skips leading rows.

use crate::http::error::HttpError;

/// Upper bound for `limit`, so a single request cannot materialize an
/// arbitrarily large response.
pub const MAX_PAGE_SIZE: usize = 200;

/// A validated `limit` / `offset` pair.
#[derive(Debug, Clone, Copy)]
pub struct PageWindow {
    offset: usize,
    limit: Option<usize>,
}

impl PageWindow {
    /// Validate the raw query parameters.
    pub fn new(limit: Option<usize>, offset: Option<usize>) -> Result<Self, HttpError> {
        if let Some(limit) = limit {
            if limit == 0 || limit > MAX_PAGE_SIZE {
                return Err(HttpError::bad_request(format!(
                    "limit must be between 1 and {MAX_PAGE_SIZE}"
                )));
            }
        }
        Ok(Self {
            offset: offset.unwrap_or(0),
            limit,
        })
    }

    /// Truncate the rows to the requested window and report the pre-slice total.
    pub fn slice<T>(&self, rows: Vec<T>) -> (Vec<T>, u64) {
        let total = rows.len() as u64;
        let take = self.limit.unwrap_or(usize::MAX);
        let page = rows.into_iter().skip(self.offset).take(take).collect();
        (page, total)
    }
}

/// Case-insensitive substring match used by the `q` filter.
pub fn matches_query(value: &str, query: &str) -> bool {
    value.to_lowercase().contains(query)
}

#[cfg(test)]
mod tests {
    use super::{PageWindow, MAX_PAGE_SIZE};

    #[test]
    fn rejects_out_of_range_limits() {
        assert!(PageWindow::new(Some(0), None).is_err());
        assert!(PageWindow::new(Some(MAX_PAGE_SIZE + 1), None).is_err());
        assert!(PageWindow::new(Some(1), None).is_ok());
        assert!(PageWindow::new(Some(MAX_PAGE_SIZE), None).is_ok());
    }

    #[test]
    fn slices_without_limit_but_with_offset() {
        let window = PageWindow::new(None, Some(2)).expect("valid window");
        let (rows, total) = window.slice(vec![1, 2, 3, 4]);
        assert_eq!(rows, vec![3, 4]);
        assert_eq!(total, 4);
    }

    #[test]
    fn offset_past_the_end_yields_empty_page() {
        let window = PageWindow::new(Some(10), Some(5)).expect("valid window");
        let (rows, total) = window.slice(vec![1, 2, 3]);
        assert!(rows.is_empty());
        assert_eq!(total, 3);
    }
}
