//! The suppression-marker check shared by the per-file rules (`crate::rules`)
//! and the architecture lints (`crate::arch`). It is a leaf module so both
//! can depend on it without a cycle.

/// Suppress check: finds `perf-lint:expect(<rule>, reason = "...")` on the
/// flagged line itself or in the contiguous comment block immediately above
/// it, and returns the documented reason. Stacked markers of different rules
/// on one site are supported, while a marker never reaches past a code line
/// to suppress the unmarked neighbour below it. `lines` is the file's text,
/// 0-based; the flagged line's own index is `line - 1`.
pub(crate) fn suppression_reason(lines: &[&str], line: usize, rule: &str) -> Option<String> {
    let check_line = |idx: usize| -> Option<String> {
        let text = lines.get(idx)?;
        let marker = text
            .find("perf-lint:expect(")
            .map(|pos| &text[pos + "perf-lint:expect(".len()..])
            .or_else(|| {
                text.find("rtcl-lint:expect(")
                    .map(|pos| &text[pos + "rtcl-lint:expect(".len()..])
            })?;
        // Rule names never contain commas and always lead the marker;
        // the reason is the quoted string after `reason = "` — located
        // independently of any `)` inside the reason text.
        let has_rule = marker.split(',').next().is_some_and(|r| r.trim() == rule);
        if !has_rule {
            return None;
        }
        let pos = marker.find("reason = \"")?;
        let tail = &marker[pos + "reason = \"".len()..];
        let reason = tail.split('"').next().unwrap_or("");
        if reason.is_empty() {
            return None;
        }
        Some(reason.to_string())
    };

    if line == 0 {
        return None;
    }
    if let Some(reason) = check_line(line - 1) {
        return Some(reason);
    }
    if line >= 2 {
        let mut idx = line - 2; // 0-based index of the line directly above
        while let Some(text) = lines.get(idx) {
            if !text.trim_start().starts_with("//") {
                break;
            }
            if let Some(reason) = check_line(idx) {
                return Some(reason);
            }
            if idx == 0 {
                break;
            }
            idx -= 1;
        }
    }
    None
}
