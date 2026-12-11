//! The natural-language summary of a `/api/query` result for LLM tools (`backend/app/services/query.py`).

pub const MAX_LIMIT: i64 = 200;

/// What a query asked for, as the summary names it.
#[derive(Debug, Default)]
pub struct Asked<'a> {
    pub tenant: Option<&'a str>,
    pub level: Option<&'a str>,
    pub iflow: Option<&'a str>,
    pub grep: Option<&'a str>,
    pub date_from: Option<&'a str>,
    pub date_to: Option<&'a str>,
}

pub fn summarize(asked: &Asked<'_>, total: i64, returned: usize, limit: i64) -> String {
    fn given(value: Option<&str>) -> Option<&str> {
        value.filter(|v| !v.is_empty())
    }
    let mut parts = Vec::new();
    if let Some(tenant) = given(asked.tenant) {
        parts.push(format!("tenant={tenant}"));
    }
    if let Some(level) = given(asked.level) {
        parts.push(format!("level={}", level.to_uppercase()));
    }
    if let Some(iflow) = given(asked.iflow) {
        parts.push(format!("iflow~'{iflow}'"));
    }
    if let Some(grep) = given(asked.grep) {
        parts.push(format!("grep='{grep}'"));
    }
    if given(asked.date_from).is_some() || given(asked.date_to).is_some() {
        let (from, to) = (given(asked.date_from).unwrap_or("..."), given(asked.date_to).unwrap_or("..."));
        parts.push(format!("range=[{from} → {to}]"));
    }
    let filter = if parts.is_empty() { "no filters".to_owned() } else { parts.join(", ") };
    let entries = if total == 1 { "entry" } else { "entries" };
    let mut summary = format!("Found {total} log {entries} matching {filter}. Returning {returned} of {total}.");
    if total > limit {
        summary.push_str(&format!(" Use a stricter filter or increase limit (max {MAX_LIMIT}) to see more."));
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_summary_names_the_filters_and_the_counts() {
        assert_eq!(
            summarize(&Asked::default(), 5, 5, 50),
            "Found 5 log entries matching no filters. Returning 5 of 5."
        );
        assert_eq!(summarize(&Asked::default(), 1, 1, 50), "Found 1 log entry matching no filters. Returning 1 of 1.");
        let asked = Asked {
            tenant: Some("mock"),
            level: Some("error"),
            iflow: Some("Order"),
            grep: Some("fail"),
            date_from: Some("2026-01-01"),
            date_to: None,
        };
        assert_eq!(
            summarize(&asked, 2, 2, 50),
            "Found 2 log entries matching tenant=mock, level=ERROR, iflow~'Order', grep='fail', range=[2026-01-01 → ...]. \
             Returning 2 of 2."
        );
        let asked = Asked { date_to: Some("2026-01-02"), ..Asked::default() };
        assert!(summarize(&asked, 0, 0, 50).contains("range=[... → 2026-01-02]"));
    }

    #[test]
    fn the_summary_says_when_there_is_more() {
        let summary = summarize(&Asked::default(), 300, 200, 200);
        assert!(
            summary.ends_with("Returning 200 of 300. Use a stricter filter or increase limit (max 200) to see more.")
        );
        assert!(!summarize(&Asked::default(), 50, 50, 50).contains("stricter"));
    }

    #[test]
    fn empty_filters_are_not_named() {
        let asked = Asked { tenant: Some(""), level: Some(""), grep: Some(""), ..Asked::default() };
        assert_eq!(summarize(&asked, 0, 0, 50), "Found 0 log entries matching no filters. Returning 0 of 0.");
    }
}
