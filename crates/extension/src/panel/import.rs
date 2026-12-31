use super::Inner;
use super::controls::plural;
use super::state::{CheckedPair, ImportJob, Record, approved_plan};
use contract::MatchReport;
use rawmakase_extension::Context;
use std::sync::Arc;

impl Inner {
    /// Checks the chosen catalogs, or imports what the last check showed.
    pub(super) fn start_import(self: &Arc<Self>, cx: &Context, job: ImportJob) {
        let mut state = self.lock();
        if state.job.is_some() {
            return;
        }
        let (Some(lightroom), Some(rawmakase)) =
            (state.lightroom_path.clone(), state.rawmakase_path.clone())
        else {
            state.import_error = Some("Choose both catalog files first.".into());
            return;
        };
        let approved = match job {
            ImportJob::Checking => {
                state.last_check = None;
                None
            }
            ImportJob::Importing => match approved_plan(&state) {
                Some(plan) => Some(plan.to_string()),
                None => return,
            },
        };
        state.job = Some(job);
        state.import_result = None;
        state.import_error = None;
        drop(state);

        let data_dir = cx.data_dir().to_path_buf();
        let (lr, rm) = (lightroom.clone(), rawmakase.clone());
        let work = move |inner: &Self| {
            // An import may add or move copies a delivery has already read.
            let _process = match job {
                ImportJob::Checking => inner.process_lock.acquire(&data_dir)?,
                ImportJob::Importing => inner.process_lock.acquire_alone(&data_dir)?,
            };
            let ledger =
                (inner.ledger)(&data_dir).map_err(|e| format!("Couldn't open the record: {e}"))?;
            let report = ledger
                .import(&lr, &rm, approved.as_deref())
                .map_err(|e| e.to_string());
            Ok((report, Record::read(&*ledger)))
        };
        let started = self.spawn(cx.host(), "smugmug-import", work, move |_, state, outcome| {
            state.job = None;
            let report = outcome.and_then(|(report, record)| {
                state.record = record;
                report
            });
            match (job, report) {
                (ImportJob::Checking, report) => {
                    state.last_check = Some(CheckedPair {
                        lightroom,
                        rawmakase,
                        report,
                    });
                }
                (ImportJob::Importing, Ok(report)) => {
                    state.last_check = None;
                    state.import_result = Some(format_import_done(&report));
                }
                (ImportJob::Importing, Err(why)) if why.contains("plan changed") => {
                    state.last_check = None;
                    state.import_error = Some(
                        "The catalogs or record changed since Check — run Check again before importing."
                            .into(),
                    );
                }
                (ImportJob::Importing, Err(why)) => state.import_error = Some(why),
            }
            true
        });
        if let Err(why) = started {
            let mut state = self.lock();
            state.job = None;
            state.import_error = Some(why);
        }
    }
}

fn format_import_done(report: &MatchReport) -> String {
    format!(
        "Imported {} {} of {} {} across {} {}",
        report.matched,
        plural(report.matched, "copy", "copies"),
        report.photos,
        plural(report.photos, "photo", "photos"),
        report.galleries,
        plural(report.galleries, "gallery", "galleries"),
    )
}
