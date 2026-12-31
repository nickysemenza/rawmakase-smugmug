use super::controls::plural;
use contract::MatchReport;

pub(super) fn format_published(count: Option<usize>) -> String {
    match count {
        None => "Couldn't read the record".into(),
        Some(0) => "None yet".into(),
        Some(1) => "1 photo".into(),
        Some(n) => format!("{n} photos"),
    }
}

pub(super) fn format_check_report(report: &MatchReport) -> String {
    let mut parts = vec![format!(
        "Matched {} {} of {} {} in {} {} ({} in Lightroom)",
        report.matched,
        plural(report.matched, "copy", "copies"),
        report.photos,
        plural(report.photos, "photo", "photos"),
        report.galleries,
        plural(report.galleries, "gallery", "galleries"),
        report.published,
    )];
    if report.already_known > 0 {
        parts.push(format!("{} already known", report.already_known));
    }
    if report.missing > 0 {
        parts.push(format!("{} missing from this catalog", report.missing));
    }
    if report.other_services > 0 {
        parts.push(format!("{} on other services", report.other_services));
    }
    parts.join(" · ")
}
