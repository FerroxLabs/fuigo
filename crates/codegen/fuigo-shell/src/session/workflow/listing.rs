//! Rendered under the skill catalog in the baseline `<system-reminder>` so the model can launch a saved workflow by name the same way it sees skills.

use super::registry::WorkflowListing;
use fuigo_tools::util::truncate_str_with_marker;

/// Per-entry cap on description and when_to_use combined.
/// The script body is loaded on launch, so the listing stays terse.
const MAX_LISTING_COMBINED_BYTES: usize = 400;
const MIN_FIELD_BYTES: usize = 20;
/// Total cap on the catalog body, so hundreds of saved workflows cannot grow the reminder without bound.
const MAX_LISTING_TOTAL_BYTES: usize = 8 * 1024;

pub(crate) const WORKFLOW_LISTING_HEADER: &str = "The following workflows are available:\n\n";

pub(crate) fn limit_message(pause: &super::tracker::LimitPause, wait: bool) -> String {
    let reason = match pause.hit.kind {
        crate::sampling::LimitKind::Usage => "usage limit",
        crate::sampling::LimitKind::Rate => "rate limit",
    };
    if pause.switch_refused {
        return format!("paused: {reason}, model switch refused. Use /workflow resume.");
    }
    if pause.auto_resumes >= super::tracker::MAX_AUTO_RESUMES {
        return format!("paused: {reason}, automatic resume cap reached. Use /workflow resume.");
    }
    match pause.hit.reset_at {
        Some(reset) if wait => format!(
            "paused: {reason}, resumes {}",
            reset.with_timezone(&chrono::Local).format("%H:%M")
        ),
        Some(_) => format!(
            "paused: {reason}, reset outside the automatic wait window. Use /workflow resume."
        ),
        None => format!("paused: {reason}, reset time unknown. Use /workflow resume."),
    }
}

pub(crate) fn format_workflow_listing(workflows: &[WorkflowListing]) -> Option<String> {
    if workflows.is_empty() {
        return None;
    }
    let mut body = String::from(WORKFLOW_LISTING_HEADER);
    for (i, workflow) in workflows.iter().enumerate() {
        let entry = format_entry(workflow);
        if body.len() + entry.len() + 1 > MAX_LISTING_TOTAL_BYTES {
            body.push_str(&format!("\n... and {} more workflows", workflows.len() - i));
            break;
        }
        if i > 0 {
            body.push('\n');
        }
        body.push_str(&entry);
    }
    Some(body)
}

/// Concatenate the skill listing and the workflow listing for one reminder.
pub(crate) fn merge_listing_sections(
    skills: Option<&str>,
    workflows: Option<&str>,
) -> Option<String> {
    match (
        skills.filter(|text| !text.is_empty()),
        workflows.filter(|text| !text.is_empty()),
    ) {
        (Some(skills), Some(workflows)) => Some(format!("{skills}\n\n{workflows}")),
        (Some(skills), None) => Some(skills.to_string()),
        (None, Some(workflows)) => Some(workflows.to_string()),
        (None, None) => None,
    }
}

fn format_entry(workflow: &WorkflowListing) -> String {
    let (desc_budget, wtu_budget) = field_budgets(workflow);
    let desc = truncate_str_with_marker(&workflow.description, desc_budget);
    let mut out = format!("- {}: {desc}", workflow.name);
    if let Some(when) = workflow
        .when_to_use
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        let when = truncate_str_with_marker(when, wtu_budget);
        out.push_str(&format!("\n  Use when: {when}"));
    }
    if let Some(path) = workflow.path.as_deref().filter(|text| !text.is_empty()) {
        out.push_str(&format!("\n  Absolute path: {path}"));
    }
    out
}

fn field_budgets(workflow: &WorkflowListing) -> (usize, usize) {
    let Some(when) = workflow
        .when_to_use
        .as_deref()
        .filter(|text| !text.is_empty())
    else {
        return (MAX_LISTING_COMBINED_BYTES, 0);
    };
    let desc_len = workflow.description.len().max(1);
    let when_len = when.len().max(1);
    let combined = desc_len + when_len;
    let desc_budget = MAX_LISTING_COMBINED_BYTES * desc_len / combined;
    let wtu_budget = MAX_LISTING_COMBINED_BYTES.saturating_sub(desc_budget);
    if desc_budget < MIN_FIELD_BYTES && wtu_budget > MIN_FIELD_BYTES {
        (
            MIN_FIELD_BYTES,
            MAX_LISTING_COMBINED_BYTES.saturating_sub(MIN_FIELD_BYTES),
        )
    } else if wtu_budget < MIN_FIELD_BYTES && desc_budget > MIN_FIELD_BYTES {
        (
            MAX_LISTING_COMBINED_BYTES.saturating_sub(MIN_FIELD_BYTES),
            MIN_FIELD_BYTES,
        )
    } else {
        (desc_budget, wtu_budget)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(
        name: &str,
        description: &str,
        when_to_use: Option<&str>,
        source: &'static str,
        path: Option<&str>,
    ) -> WorkflowListing {
        WorkflowListing {
            name: name.to_string(),
            description: description.to_string(),
            when_to_use: when_to_use.map(str::to_string),
            source,
            path: path.map(str::to_string),
        }
    }

    #[test]
    fn catalog_total_is_budgeted() {
        let many: Vec<_> = (0..500)
            .map(|i| listing(&format!("wf-{i}"), &"d".repeat(300), None, "user", None))
            .collect();
        let text = format_workflow_listing(&many).unwrap();
        assert!(text.len() <= MAX_LISTING_TOTAL_BYTES + 64, "{}", text.len());
        assert!(text.contains("more workflows"));
        let few = format_workflow_listing(&many[..3]).unwrap();
        assert!(!few.contains("more workflows"));
    }

    #[test]
    fn empty_catalog_is_none() {
        assert!(format_workflow_listing(&[]).is_none());
    }

    #[test]
    fn builtin_has_when_to_use_and_no_path() {
        let text = format_workflow_listing(&[listing(
            "deep-research",
            "Research a query with citations.",
            Some("Compare or research a question that needs sourced claims"),
            "builtin",
            None,
        )])
        .unwrap();
        assert!(text.contains("- deep-research: Research a query with citations."));
        assert!(
            text.contains("  Use when: Compare or research a question that needs sourced claims")
        );
        assert!(!text.contains("Source:"));
        assert!(!text.contains("Absolute path"));
        assert!(!text.contains("CARGO_MANIFEST_DIR"));
    }

    #[test]
    fn file_backed_entry_includes_when_to_use_and_path() {
        let text = format_workflow_listing(&[listing(
            "review-pr",
            "Review a GitHub PR and post findings.",
            Some("Review a pull request"),
            "user",
            Some("/Users/dev/.fuigo/workflows/review-pr.rhai"),
        )])
        .unwrap();
        assert!(text.contains("- review-pr: Review a GitHub PR and post findings."));
        assert!(text.contains("  Use when: Review a pull request"));
        assert!(!text.contains("Source:"));
        assert!(text.contains("  Absolute path: /Users/dev/.fuigo/workflows/review-pr.rhai"));
    }

    #[test]
    fn merge_puts_workflows_under_skills() {
        let merged = merge_listing_sections(
            Some("The following skills are available for use:\n\n- commit: Make a commit."),
            Some("The following workflows are available:\n\n- review-pr: Review a PR."),
        )
        .unwrap();
        assert!(merged.contains("- commit: Make a commit."));
        assert!(merged.contains("- review-pr: Review a PR."));
        assert!(
            merged.find("commit").unwrap() < merged.find("review-pr").unwrap(),
            "workflows must follow skills in merged listing:\n{merged}"
        );
    }

    #[test]
    fn merge_survives_a_missing_side() {
        assert_eq!(
            merge_listing_sections(Some("skills"), None).as_deref(),
            Some("skills")
        );
        assert_eq!(
            merge_listing_sections(None, Some("workflows")).as_deref(),
            Some("workflows")
        );
        assert!(merge_listing_sections(None, None).is_none());
        assert!(merge_listing_sections(Some(""), Some("")).is_none());
    }
}
