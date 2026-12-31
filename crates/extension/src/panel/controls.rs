use super::state::PanelState;
use super::{CTRL_PAGE, PAGE_SETUP, PAGE_SYNC, setup_page, sync_page};
use rawmakase_extension::protocol::controls::{
    Choice as PageOption, Condition, Control, ControlKind,
};
use std::path::PathBuf;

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
    let first = if state.signed_in_name.is_some() {
        PAGE_SYNC
    } else {
        PAGE_SETUP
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
        ..help("")
    }];
    for (id, items) in [
        (PAGE_SYNC, sync_page::controls(state)),
        (PAGE_SETUP, setup_page::controls(state)),
    ] {
        controls.extend(items.into_iter().map(|control| Control {
            visible_when: Some(Condition {
                control: CTRL_PAGE.into(),
                equals: id.into(),
            }),
            ..control
        }));
    }
    controls
}

pub(super) fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 { one } else { many }
}

pub(super) fn push_more_help(out: &mut Vec<Control>, total: usize, max: usize) {
    if total > max {
        out.push(help(&format!("…and {} more", total - max)));
    }
}

fn control(kind: ControlKind) -> Control {
    Control {
        id: None,
        label: None,
        help: None,
        visible_when: None,
        disabled: false,
        kind,
    }
}

pub(super) fn section(title: &str, controls: Vec<Control>) -> Control {
    control(ControlKind::Section {
        title: title.into(),
        controls,
        collapsed: false,
    })
}

pub(super) fn label(title: &str, text: &str) -> Control {
    Control {
        label: Some(title.into()),
        ..control(ControlKind::Label { text: text.into() })
    }
}

pub(super) fn help(text: &str) -> Control {
    control(ControlKind::Help { text: text.into() })
}

pub(super) fn button(id: &str, title: &str, disabled: bool) -> Control {
    Control {
        id: Some(id.into()),
        disabled,
        ..control(ControlKind::Button {
            title: title.into(),
        })
    }
}

pub(super) fn progress() -> Control {
    control(ControlKind::Progress { value: None })
}

pub(super) fn file(
    id: &str,
    title: &str,
    path: Option<&PathBuf>,
    ext: &str,
    disabled: bool,
) -> Control {
    Control {
        id: Some(id.into()),
        label: Some(title.into()),
        disabled,
        ..control(ControlKind::File {
            value: path.map(|p| p.display().to_string()),
            extensions: vec![ext.into()],
        })
    }
}
