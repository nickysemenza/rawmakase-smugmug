use super::setup_page::{format_check_report, format_published};
use super::state::{ImportJob, PanelState, UnsettledState, approved_plan};
use super::sync_page::{refreshed_controls, send_controls};
use super::{
    CREATED, CTRL_CANCEL_SIGN_IN, CTRL_CHECK, CTRL_IMPORT, CTRL_LIGHTROOM, CTRL_PAGE,
    CTRL_RAWMAKASE, CTRL_REFRESH, CTRL_SIGN_IN, CTRL_SIGN_OUT, DROP_LINK, KEEP_LINK, KEEP_LIST,
    MAX_SHOWN_CREATIONS, MAX_SHOWN_DOUBTS, MAX_SHOWN_PROBLEMS, MAX_SHOWN_UNSETTLED, NOT_CREATED,
    PAGE_SETUP, PAGE_SYNC, RETIRE_LIST,
};
use crate::plan;
use rawmakase_extension::protocol::controls::{
    Choice as PageOption, Condition, Control, ControlKind,
};

/// Local date and time.
pub(crate) fn format_time(unix_secs: i64) -> String {
    jiff::Timestamp::from_second(unix_secs).map_or_else(
        |_| "at an unknown time".into(),
        |at| {
            let at = at.to_zoned_datetime(jiff::tz::TimeZone::system());
            at.strftime("%Y-%m-%d %H:%M").to_string()
        },
    )
}

pub(super) fn build_controls(state: &PanelState) -> Vec<Control> {
    let mut account = Vec::new();
    if state.signing_in {
        account.push(label_control(
            "Account",
            "Signing in — finish in your browser",
        ));
        account.push(progress_control());
        account.push(button_control(CTRL_CANCEL_SIGN_IN, "Cancel", false));
    } else if let Some(name) = &state.signed_in_name {
        account.push(label_control("Signed in as", name));
        account.push(button_control(CTRL_SIGN_OUT, "Sign out", false));
    } else {
        account.push(label_control("Account", "Not signed in"));
        account.push(button_control(CTRL_SIGN_IN, "Sign in", false));
    }
    if let Some(err) = &state.account_error {
        account.push(help_control(err));
    }
    account.push(label_control(
        "Published photos",
        &format_published(state.record.published),
    ));

    let mut sync = Vec::new();
    let busy_sending = state.deciding || state.refreshing;
    if !state.record.all_settled() {
        let mut unconfirmed = Vec::new();
        match &state.record.unsettled {
            UnsettledState::Unknown(why) => {
                unconfirmed.push(label_control(
                    "Pending",
                    "Unknown — couldn't read unconfirmed sends",
                ));
                unconfirmed.push(help_control(why));
            }
            UnsettledState::Known(list) => {
                let n = list.len();
                unconfirmed.push(label_control(
                    "Pending",
                    &format!("{n} unconfirmed {}", plural(n, "send", "sends")),
                ));
                unconfirmed.push(help_control(
                    "SmugMug never confirmed these, so nothing more is sent for their photos until you say what happened. Look on SmugMug, check the page, then choose.",
                ));
                for sending in list.iter().take(MAX_SHOWN_UNSETTLED) {
                    let look = state.looks.get(&sending.id);
                    send_controls(sending, look, state.deciding, &mut unconfirmed);
                }
                if n > MAX_SHOWN_UNSETTLED {
                    let more = n - MAX_SHOWN_UNSETTLED;
                    unconfirmed.push(help_control(&format!("…and {more} more")));
                }
            }
        }
        if state.deciding {
            unconfirmed.push(progress_control());
        }
        if let Some(status) = &state.send_status {
            unconfirmed.push(help_control(status));
        }
        sync.push(section_control("Unconfirmed sends", unconfirmed));
    }
    if let Err(why) = &state.record.creations
        && matches!(state.record.unsettled, UnsettledState::Known(_))
    {
        let why = format!("Couldn't read which galleries are unconfirmed: {why}");
        sync.push(help_control(&why));
    }
    let pending = state.record.creations.as_deref().unwrap_or_default();
    if !pending.is_empty() {
        let mut creations = vec![help_control(
            "SmugMug never confirmed creating these. Look for them on your site first: after you say it isn't there, the next export creates it once more. If it is there, refresh afterwards and link it.",
        )];
        for creation in pending.iter().take(MAX_SHOWN_CREATIONS) {
            let what = if creation.folder { "Folder" } else { "Gallery" };
            let time = format_time(creation.started);
            creations.push(label_control(what, &format!("{} · {time}", creation.shown)));
            let id = creation.id;
            creations.push(button_control(
                &format!("{CREATED}{id}"),
                "It's there",
                busy_sending,
            ));
            creations.push(button_control(
                &format!("{NOT_CREATED}{id}"),
                "It isn't there",
                busy_sending,
            ));
        }
        if let Some(more) = pending.len().checked_sub(MAX_SHOWN_CREATIONS + 1) {
            creations.push(help_control(&format!("…and {} more", more + 1)));
        }
        sync.push(section_control("Unconfirmed galleries", creations));
    }
    if state.record.all_settled()
        && let Some(status) = &state.send_status
    {
        sync.push(help_control(status));
    }

    if let Some(doubts) = &state.doubts
        && (!doubts.lists.is_empty() || !doubts.links.is_empty())
    {
        let mut items = Vec::new();
        let mut shown = 0usize;
        let total = doubts.lists.len() + doubts.links.len();
        for d in &doubts.lists {
            if shown >= MAX_SHOWN_DOUBTS {
                break;
            }
            items.push(label_control("List", &plan::list_doubt_text(d)));
            if d.in_root {
                items.push(button_control(
                    &format!("{KEEP_LIST}{}", d.collection),
                    "It's still the list",
                    busy_sending,
                ));
            }
            items.push(button_control(
                &format!("{RETIRE_LIST}{}", d.collection),
                "It's my own collection",
                busy_sending,
            ));
            shown += 1;
        }
        for d in &doubts.links {
            if shown >= MAX_SHOWN_DOUBTS {
                break;
            }
            let text = if d.current_kind == "collection" {
                format!(
                    "{} used to be {}. Nothing is sent for it until you choose.",
                    d.current_name, d.gallery
                )
            } else {
                format!(
                    "{} (was {}) is no longer a collection.",
                    d.current_name, d.gallery
                )
            };
            items.push(label_control("Gallery", &text));
            if d.current_kind == "collection" {
                items.push(button_control(
                    &format!("{KEEP_LINK}{}", d.collection),
                    &format!("Still {}", d.gallery),
                    busy_sending,
                ));
            }
            items.push(button_control(
                &format!("{DROP_LINK}{}", d.collection),
                "Something else",
                busy_sending,
            ));
            shown += 1;
        }
        if total > MAX_SHOWN_DOUBTS {
            items.push(help_control(&format!(
                "…and {} more",
                total - MAX_SHOWN_DOUBTS
            )));
        }
        sync.push(section_control("Collections to confirm", items));
    }

    match &state.refreshed {
        Some(Ok(done)) => sync.extend(refreshed_controls(done, state.links_from, busy_sending)),
        Some(Err(why)) => sync.push(help_control(why)),
        None => {}
    }
    sync.push(button_control(CTRL_REFRESH, "Refresh", state.refreshing));
    sync.push(help_control(if state.refreshing {
        "Close Preferences and it goes ahead."
    } else {
        "Lists what changed in the Library's collections under SmugMug. Then select Needs publishing and Needs republishing there, and export with Sync galleries."
    }));
    let busy = state.job.is_some();
    let have_both = state.lightroom_path.is_some() && state.rawmakase_path.is_some();
    let mut lightroom = vec![
        Control {
            id: Some(CTRL_LIGHTROOM.into()),
            label: Some("Lightroom catalog".into()),
            help: None,
            visible_when: None,
            disabled: busy,
            kind: ControlKind::File {
                value: state
                    .lightroom_path
                    .as_ref()
                    .map(|p| p.display().to_string()),
                extensions: vec!["lrcat".into()],
            },
        },
        Control {
            id: Some(CTRL_RAWMAKASE.into()),
            label: Some("RAWmakase catalog".into()),
            help: None,
            visible_when: None,
            disabled: busy,
            kind: ControlKind::File {
                value: state
                    .rawmakase_path
                    .as_ref()
                    .map(|p| p.display().to_string()),
                extensions: vec!["rawmakase".into()],
            },
        },
        button_control(CTRL_CHECK, "Check", busy || !have_both),
        button_control(CTRL_IMPORT, "Import", approved_plan(state).is_none()),
    ];

    match &state.record.unsettled {
        UnsettledState::Unknown(_) => {
            lightroom.push(help_control(
                "Import is blocked because unconfirmed sends couldn't be read.",
            ));
        }
        UnsettledState::Known(list) if !list.is_empty() => {
            lightroom.push(help_control(
                "Import is blocked by unconfirmed sends — resolve them above first.",
            ));
        }
        UnsettledState::Known(_) => {}
    }

    match state.job {
        Some(ImportJob::Checking) => {
            lightroom.push(label_control("Status", "Checking catalogs…"));
            lightroom.push(progress_control());
        }
        Some(ImportJob::Importing) => {
            lightroom.push(label_control("Status", "Importing galleries…"));
            lightroom.push(progress_control());
        }
        None => {}
    }

    if let Some(done) = &state.import_result {
        lightroom.push(label_control("Result", done));
    }
    if let Some(err) = &state.import_error {
        lightroom.push(help_control(err));
    }

    let check_matches_current = state.last_check.as_ref().is_some_and(|c| {
        state.lightroom_path.as_ref() == Some(&c.lightroom)
            && state.rawmakase_path.as_ref() == Some(&c.rawmakase)
    });
    if check_matches_current && let Some(checked) = &state.last_check {
        match &checked.report {
            Ok(report) => {
                lightroom.push(label_control("Check", &format_check_report(report)));
                for problem in report.problems.iter().take(MAX_SHOWN_PROBLEMS) {
                    lightroom.push(help_control(problem));
                }
                if report.problems.len() > MAX_SHOWN_PROBLEMS {
                    let more = report.problems.len() - MAX_SHOWN_PROBLEMS;
                    lightroom.push(help_control(&format!("…and {more} more")));
                }
            }
            Err(err) => {
                lightroom.push(help_control(&format!("Check failed: {err}")));
            }
        }
    }

    let setup = vec![
        section_control("Account", account),
        section_control("Bring in Lightroom galleries", lightroom),
    ];
    let first = match state.signed_in_name.is_some() {
        true => PAGE_SYNC,
        false => PAGE_SETUP,
    };
    let page = state.page.unwrap_or(first);
    let option = |id: &str, title: &str| PageOption {
        id: id.into(),
        title: title.into(),
    };
    let mut controls = vec![Control {
        id: Some(CTRL_PAGE.into()),
        kind: ControlKind::Segmented {
            options: vec![option(PAGE_SYNC, "Sync"), option(PAGE_SETUP, "Setup")],
            value: page.into(),
        },
        ..help_control("")
    }];
    for (id, page) in [(PAGE_SYNC, sync), (PAGE_SETUP, setup)] {
        controls.extend(page.into_iter().map(|control| Control {
            visible_when: Some(Condition {
                control: CTRL_PAGE.into(),
                equals: id.into(),
            }),
            ..control
        }));
    }
    controls
}

pub(super) fn section_control(title: &str, controls: Vec<Control>) -> Control {
    Control {
        id: None,
        label: None,
        help: None,
        visible_when: None,
        disabled: false,
        kind: ControlKind::Section {
            title: title.into(),
            controls,
            collapsed: false,
        },
    }
}

pub(super) fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 { one } else { many }
}

pub(super) fn label_control(label: &str, text: &str) -> Control {
    Control {
        id: None,
        label: Some(label.into()),
        help: None,
        visible_when: None,
        disabled: false,
        kind: ControlKind::Label { text: text.into() },
    }
}

pub(super) fn help_control(text: &str) -> Control {
    Control {
        id: None,
        label: None,
        help: None,
        visible_when: None,
        disabled: false,
        kind: ControlKind::Help { text: text.into() },
    }
}

pub(super) fn button_control(id: &str, title: &str, disabled: bool) -> Control {
    Control {
        id: Some(id.into()),
        label: None,
        help: None,
        visible_when: None,
        disabled,
        kind: ControlKind::Button {
            title: title.into(),
        },
    }
}

pub(super) fn progress_control() -> Control {
    Control {
        id: None,
        label: None,
        help: None,
        visible_when: None,
        disabled: false,
        kind: ControlKind::Progress { value: None },
    }
}
