//! What a resumed run goes back to, decided once, before it starts again.

use std::path::Path;

use anyhow::Result;
use mur_common::fleet::{Job, JobStatus};
use mur_common::skill::manifest::ProcedureStep;

use super::ResumeFrom;
use crate::cmd::fleet::jobs;

/// The iteration a resumed run goes back to (design §5.4).
pub(in super::super) struct Reentry {
    pub goal: String,
    /// The job it had claimed: still `Running`, never claimed again, so the
    /// queue does not hand this iteration a second one.
    pub job: Option<Job>,
    /// The plan it was running; empty when it has to be planned again.
    pub procedure: Vec<ProcedureStep>,
}

impl Reentry {
    pub fn job_id(&self) -> Option<&str> {
        self.job.as_ref().map(|j| j.id.as_str())
    }
}

/// What was under way at the pause. `None` when nothing is left of it, and the
/// run picks its next work as it always does:
/// - the pause came between iterations, or
/// - the job was settled since, by a hand edit or a reconcile. It is not
///   revived and the plan was its own, so that iteration is closed and
///   `iteration` moves past it: under the same id, the job's finished steps
///   would pass for the next work's.
pub(in super::super) fn under_way(
    mur_home: &Path,
    name: &str,
    standing_goal: &str,
    r: &ResumeFrom,
    iteration: &mut u32,
) -> Result<Option<Reentry>> {
    let Some(job_id) = r.job_id.as_deref() else {
        return Ok((!r.procedure.is_empty()).then(|| Reentry {
            goal: standing_goal.to_string(),
            job: None,
            procedure: r.procedure.clone(),
        }));
    };
    let job = jobs::list_jobs_raw(mur_home, name)?
        .into_iter()
        .find(|j| j.id == job_id && j.status == JobStatus::Running);
    if job.is_none() {
        // Or `mur fleet status` keeps showing it as paused.
        let id = format!("{}-{iteration}", r.run_id);
        let _ = crate::run_status::store::update_in_fleet(mur_home, name, &id, |rec| {
            rec.state = crate::run_status::State::Stopped
        });
        *iteration += 1;
    }
    Ok(job.map(|job| Reentry {
        goal: job.text.clone(),
        job: Some(job),
        procedure: r.procedure.clone(),
    }))
}
