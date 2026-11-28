//! Result types — the public return shapes of the entry points.
//!
//! The typed rows the command layer renders; the search functions never print.

use mtui_types::OverviewResult;
use serde::Serialize;

/// One row in a Single Incidents / Aggregated Updates section.
///
/// `status` is one of: `"passed"`, `"failed"`, `"running"`, `"missing"` (no
/// openQA job group, or no build found in the date window for aggregated
/// updates), `"error"` (the job-group lookup or the openQA query failed; `note`
/// carries the cause).
///
/// `Serialize` (only) lets Phase 4's `authoring::overview` park these rows
/// verbatim under a `testing.openqa.extra` key (P4-D6) — nothing here reads
/// JSON back into this type.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct VersionResult {
    /// The SLE version label (e.g. `15-SP5`).
    pub version: String,
    /// The browser-facing openQA overview URL (empty when unresolved).
    pub url: String,
    /// One of `passed` / `failed` / `running` / `missing` / `error`.
    pub status: String,
    /// Number of failed jobs (populated when `status == "failed"`).
    pub failed_count: usize,
    /// Number of running/scheduled jobs (populated when `status == "running"`).
    pub running_count: usize,
    /// A free-form note (e.g. the reason for a `missing`/`error` row).
    pub note: String,
}

/// Aggregated Updates results for one job group (e.g. `core`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct GroupResult {
    /// The short group name (e.g. `core`, `sap`, `cloud`).
    pub group: String,
    /// The per-version rows for this group.
    pub versions: Vec<VersionResult>,
}

/// One build-check log entry parsed from qam.suse.de.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct BuildCheckResult {
    /// The full URL of the `.log` file.
    pub url: String,
    /// The extracted test-summary lines (folded to first/last when long).
    pub matches: Vec<String>,
    /// A one-line summary when the match list was folded (else empty).
    pub summary: String,
}

/// One openQA job for an incident build.
///
/// `result` is openQA's job result: `passed`, `softfailed`, `failed`,
/// `parallel_failed`, `incomplete`, `skipped` or `obsoleted` (cancelled because
/// a newer schedule of the build replaced it; a retrigger instead leaves the
/// original job's result and sets its `clone_id`). `test` is the scenario name
/// (the meaningful field for judging relevance — unlike the full job name it
/// does not embed the build string).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JobResult {
    /// The openQA job id.
    pub(crate) job_id: i64,
    /// The test/scenario name.
    pub test: String,
    /// The job architecture.
    pub arch: String,
    /// The openQA job result.
    pub result: String,
    /// The openQA job state. `done` and `cancelled` are terminal; any other
    /// value (`scheduled`, `assigned`, `setup`, `running`, `uploading`, ...)
    /// means the job has not finished and its `result` is not yet meaningful.
    pub state: String,
    /// The job group name (may be empty).
    pub(crate) group: String,
    /// The `FLAVOR` job setting (may be empty).
    pub flavor: String,
    /// The `VERSION` job setting (may be empty).
    pub version: String,
    /// The `MACHINE` job setting (may be empty).
    pub machine: String,
    /// The browser-facing job URL (`.../t<id>`).
    pub url: String,
    /// The `DISTRI` job setting (may be empty).
    pub distri: String,
    /// The names of the job's modules whose result is `failed`, in listing
    /// order; `None` when the listing carried no module list for the job, so
    /// which modules failed is unknown.
    pub failed_modules: Option<Vec<String>>,
    /// openQA's `reason` for the job's result: empty when the listing gives
    /// it as empty or `null`, `None` when the listing has no `reason` key.
    pub reason: Option<String>,
}

impl JobResult {
    /// Whether the job has finished: `done` and `cancelled` are openQA's
    /// terminal states; in any other the `result` is not yet meaningful.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        matches!(self.state.as_str(), "done" | "cancelled")
    }

    /// The job's [`Scenario`].
    #[must_use]
    pub fn scenario(&self) -> Scenario {
        Scenario {
            distri: self.distri.clone(),
            version: self.version.clone(),
            flavor: self.flavor.clone(),
            arch: self.arch.clone(),
            test: self.test.clone(),
            machine: self.machine.clone(),
        }
    }
}

/// What openQA runs again on every build: `DISTRI`, `VERSION`, `FLAVOR`,
/// `ARCH`, `TEST` and `MACHINE`, the key of openQA's `latest_jobs`. The job
/// group is not part of it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Scenario {
    /// The `DISTRI` setting.
    pub distri: String,
    /// The `VERSION` setting.
    pub version: String,
    /// The `FLAVOR` setting.
    pub flavor: String,
    /// The job architecture.
    pub arch: String,
    /// The test name.
    pub test: String,
    /// The `MACHINE` setting.
    pub machine: String,
}

impl Scenario {
    /// The settings as `(query key, value)` pairs, in openQA's key order.
    #[must_use]
    pub fn pairs(&self) -> [(&'static str, &str); 6] {
        [
            ("distri", &self.distri),
            ("version", &self.version),
            ("flavor", &self.flavor),
            ("arch", &self.arch),
            ("test", &self.test),
            ("machine", &self.machine),
        ]
    }
}

impl std::fmt::Display for Scenario {
    /// `distri=sle version=15-SP6 ...`, the filter a history read sends: an
    /// empty setting is left out.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = self
            .pairs()
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(" ");
        f.write_str(&text)
    }
}

/// One other build of a [`Scenario`]: its newest finished, non-obsoleted job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildOutcome {
    /// The job's `BUILD` setting.
    pub build: String,
    /// The job's result.
    pub result: String,
    /// The browser-facing job URL (`.../t<id>`).
    pub url: String,
}

/// How a [`Scenario`] did on builds other than the update's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioHistory {
    /// One outcome per other build, newest first.
    pub builds: Vec<BuildOutcome>,
    /// How many jobs the read returned, of any scenario or build.
    pub jobs_read: usize,
    /// Jobs of the scenario without a `BUILD` setting, which no build counts.
    pub jobs_without_build: usize,
    /// `false` when paging stopped before every job could be read and fewer
    /// builds than asked for were found.
    pub complete: bool,
}

/// The structured payload produced by the `openqa_overview` command.
///
/// Carries all three sections, so a consumer such as an exporter can render
/// them without re-fetching.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OpenQAOverviewResult {
    /// Results for the single-incidents section.
    pub single_incidents: Vec<VersionResult>,
    /// Results for the aggregated-updates section.
    pub aggregated_updates: Vec<GroupResult>,
    /// Results for the build-checks section.
    pub build_checks: Vec<BuildCheckResult>,
    /// Whether the user requested to skip the aggregated-updates section.
    ///
    /// When `true` the aggregated section is omitted from exported output —
    /// the absence is intentional.
    pub skip_aggregated: bool,
}

impl OverviewResult for OpenQAOverviewResult {
    /// True if any of the three sections has content.
    fn has_overview(&self) -> bool {
        !self.single_incidents.is_empty()
            || !self.aggregated_updates.is_empty()
            || !self.build_checks.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_truthiness_ignores_skip_flag() {
        let empty = OpenQAOverviewResult::default();
        assert!(!empty.has_overview());

        let skipped = OpenQAOverviewResult {
            skip_aggregated: true,
            ..Default::default()
        };
        assert!(!skipped.has_overview());

        let with_incident = OpenQAOverviewResult {
            single_incidents: vec![VersionResult::default()],
            ..Default::default()
        };
        assert!(with_incident.has_overview());
    }

    #[test]
    fn version_result_defaults() {
        let r = VersionResult {
            version: "15-SP5".into(),
            status: "passed".into(),
            ..Default::default()
        };
        assert_eq!(r.failed_count, 0);
        assert_eq!(r.running_count, 0);
        assert!(r.url.is_empty());
        assert!(r.note.is_empty());
    }

    #[test]
    fn group_and_build_check_defaults() {
        let g = GroupResult {
            group: "core".into(),
            ..Default::default()
        };
        assert!(g.versions.is_empty());
        let b = BuildCheckResult {
            url: "u".into(),
            ..Default::default()
        };
        assert!(b.matches.is_empty());
        assert!(b.summary.is_empty());
    }
}
