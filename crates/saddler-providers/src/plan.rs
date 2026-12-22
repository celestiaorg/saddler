//! ChatGPT plan names.

/// Maps Codex `planType` / ChatGPT `plan_type` keys to the CLI's display
/// names; unknown keys pass through trimmed.
pub fn format_plan(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "" => "",
        "free" => "Free",
        "go" => "Go",
        "plus" => "Plus",
        "pro" => "Pro",
        "prolite" => "Pro Lite",
        "team" => "Team",
        "self_serve_business_prolite" => "Self Serve Business ProLite",
        "self_serve_business_usage_based" => "Self Serve Business Usage Based",
        "business" => "Business",
        "ent26" | "enterprise" | "hc" => "Enterprise",
        "enterprise_cbp_automation" => "Enterprise (Automation)",
        "enterprise_cbp_usage_based" => "Enterprise CBP Usage Based",
        "education" | "edu" => "Edu",
        "edu_plus" => "Edu Plus",
        "edu_pro" => "Edu Pro",
        _ => return raw.trim().to_owned(),
    }
    .to_owned()
}
