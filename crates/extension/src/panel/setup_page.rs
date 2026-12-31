use super::controls::{button, file, help, label, plural, progress, push_more_help, section};
use super::state::{ImportJob, PanelState, UnsettledState};
use super::{
    CTRL_CANCEL_SIGN_IN, CTRL_CHECK, CTRL_IMPORT, CTRL_LIGHTROOM, CTRL_RAWMAKASE, CTRL_SIGN_IN,
    CTRL_SIGN_OUT,
};
use contract::MatchReport;
use rawmakase_extension::protocol::controls::Control;

const MAX_SHOWN_PROBLEMS: usize = 5;

pub(super) fn controls(state: &PanelState) -> Vec<Control> {
    vec![account_section(state), lightroom_section(state)]
}

fn account_section(state: &PanelState) -> Control {
    let mut out = Vec::new();
    if state.signing_in() {
        out.push(label("Account", "Signing in — finish in your browser"));
        out.push(progress());
        out.push(button(CTRL_CANCEL_SIGN_IN, "Cancel", false));
    } else if let Some(name) = &state.signed_in_name {
        out.push(label("Signed in as", name));
        out.push(button(CTRL_SIGN_OUT, "Sign out", false));
    } else {
        out.push(label("Account", "Not signed in"));
        out.push(button(CTRL_SIGN_IN, "Sign in", false));
    }
    if let Some(err) = &state.account_error {
        out.push(help(err));
    }
    out.push(label(
        "Published photos",
        &format_published(state.record.published),
    ));
    section("Account", out)
}

fn lightroom_section(state: &PanelState) -> Control {
    let busy = state.job.is_some();
    let have_both = state.lightroom_path.is_some() && state.rawmakase_path.is_some();
    let mut out = vec![
        file(
            CTRL_LIGHTROOM,
            "Lightroom catalog",
            state.lightroom_path.as_ref(),
            "lrcat",
            busy,
        ),
        file(
            CTRL_RAWMAKASE,
            "RAWmakase catalog",
            state.rawmakase_path.as_ref(),
            "rawmakase",
            busy,
        ),
        button(CTRL_CHECK, "Check", busy || !have_both),
        button(CTRL_IMPORT, "Import", state.approved_plan().is_none()),
    ];
    match &state.record.unsettled {
        UnsettledState::Unknown(_) => {
            out.push(help(
                "Import is blocked because unconfirmed sends couldn't be read.",
            ));
        }
        UnsettledState::Known(list) if !list.is_empty() => {
            out.push(help(
                "Import is blocked by unconfirmed sends — resolve them above first.",
            ));
        }
        UnsettledState::Known(_) => {}
    }
    match state.job {
        Some(ImportJob::Checking) => {
            out.push(label("Status", "Checking catalogs…"));
            out.push(progress());
        }
        Some(ImportJob::Importing) => {
            out.push(label("Status", "Importing galleries…"));
            out.push(progress());
        }
        None => {}
    }
    if let Some(done) = &state.import_result {
        out.push(label("Result", done));
    }
    if let Some(err) = &state.import_error {
        out.push(help(err));
    }
    if let Some(checked) = state.current_check() {
        match &checked.report {
            Ok(report) => {
                out.push(label("Check", &format_check_report(report)));
                for problem in report.problems.iter().take(MAX_SHOWN_PROBLEMS) {
                    out.push(help(problem));
                }
                push_more_help(&mut out, report.problems.len(), MAX_SHOWN_PROBLEMS);
            }
            Err(err) => out.push(help(&format!("Check failed: {err}"))),
        }
    }
    section("Bring in Lightroom galleries", out)
}

fn format_published(count: Option<usize>) -> String {
    match count {
        None => "Couldn't read the record".into(),
        Some(0) => "None yet".into(),
        Some(1) => "1 photo".into(),
        Some(n) => format!("{n} photos"),
    }
}

fn format_check_report(report: &MatchReport) -> String {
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
