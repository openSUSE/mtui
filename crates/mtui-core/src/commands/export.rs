//! The `export` command (authors the gathered update data onto the report document).

use std::collections::BTreeSet;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_testreport::{
    AutoExport, ChecksScope, DenyOverwrite, ExportContext, KernelExport, ManualExport, ManualHost,
};
use mtui_types::Workflow;
use mtui_types::enums::TargetState;
use mtui_types::package::VersionCheck;
use mtui_types::sanitize::{QUOTE_LIMIT, one_line_list};

use super::commit::document_check_line;
use super::openqa_overview::{OverviewOpts, OverviewParams, fetch_overview};
use super::support::{
    OpenqaCtx, add_hosts_arg, if_revision_arg, minimal_report, named_hosts, pending_edits_guard,
    print_revision, require_document, require_update, revision_gate, revision_pin, select_hosts,
    selects_hosts, session_http, stale_hash_gate, template_completion,
};
use crate::command::{Command, OneTemplate, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// Exports the gathered update data onto the report document.
///
/// Picks the exporter by the report's [`Workflow`], authors the pre/post
/// package versions and openQA results onto the document in memory (`commit`
/// uploads it) and writes the install logs. Requires a loaded report document.
/// Then prints `commit`'s `report_check` count line for the exported
/// document; it never fails the export.
///
/// ## openQA enrichment
///
/// `Manual` folds openQA results in via the report's holder: an absent "auto"
/// result is lazily built from the QEM Dashboard, then the connected-host
/// results go into [`ManualExport`]. `Auto`/`Kernel` author from their own
/// openQA results.
///
/// Every workflow also writes the `openqa_overview` result to
/// `testing.openqa.extra`, using the last saved one or fetching with that
/// command's defaults. A failed fetch warns and the export continues without
/// those rows.
///
/// A `Manual` export with no connected host (and no `-t`) writes only what needs
/// no host (`testing.openqa` and the overview) and leaves `testing.install` and
/// the install logs for a later export. With no openQA data either, it skips and
/// says so.
///
/// A `Manual` export refuses to write when *no* selected host has recorded
/// package versions (this session never ran `update`, or no package of the
/// update is tracked for the host); `--allow-unverified` writes the scaffold
/// anyway.
///
/// A `-t` selection rewrites the selected hosts' `testing.install.checks` rows
/// and keeps every other row; without one the rows are rewritten from the
/// connected hosts. The answer names the rows it did not rewrite.
///
/// Also refuses on a template that loaded with a stale Gitea hash unless
/// `--allow-stale` is given (`stale_hash_gate`). The guards are independent:
/// `--force` only overrides [`DenyOverwrite`]; `--allow-unverified` and
/// `--allow-stale` each waive one refusal.
///
/// With `--if-revision`, refuses before anything is written unless the loaded
/// document still has that revision, and prints the revision the export left.
pub struct Export;

#[async_trait]
impl Command for Export {
    fn name(&self) -> &'static str {
        "export"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Exports the gathered update data onto the report document.")
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn one_template(&self, args: &ArgMatches) -> Option<OneTemplate> {
        revision_pin(args)
    }

    /// Opts out of the driver's host-less skip: every workflow has openQA data to
    /// write at zero hosts. The host-less `Manual` rule lives in
    /// [`call`](Self::call).
    fn skip_hostless_templates(&self) -> bool {
        false
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_hosts_arg(cmd)
            .arg(
                Arg::new("force")
                    .short('f')
                    .long("force")
                    .action(ArgAction::SetTrue)
                    .help("force overwrite of existing install logs"),
            )
            .arg(
                Arg::new("allow_unverified")
                    .long("allow-unverified")
                    .action(ArgAction::SetTrue)
                    .help(
                        "write the unverified scaffold even when no selected host has \
                         recorded package versions",
                    ),
            )
            .arg(
                Arg::new("allow_stale")
                    .long("allow-stale")
                    .action(ArgAction::SetTrue)
                    .help(
                        "Export a template that loaded with a stale Gitea hash \
                         (load_template --force-continue); refused otherwise.",
                    ),
            )
            .arg(if_revision_arg(
                "Export only while the loaded document is the one this revision names (the \
                 `revision` the MCP report_* tools and session_info return); nothing is \
                 written otherwise. Acts on one template (the active one in the REPL, \
                 `template` over MCP when several are loaded): refused with \
                 --all-templates. The revision the document has after the export is printed.",
            ))
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        stale_hash_gate(session, args.get_flag("allow_stale"))?;

        let rrid = require_update(session)?;
        let revision_given = revision_gate(session, args, "nothing was written")?;
        pending_edits_guard(session, &rrid.to_string())?;
        let workflow = session.metadata().workflow();
        let force = args.get_flag("force");
        let allow_unverified = args.get_flag("allow_unverified");

        // A Manual template with no connected host still has openQA data to
        // write. A typo'd `-t` is not host-less and fails below via `select_hosts`.
        let hostless =
            workflow == Workflow::Manual && !named_hosts(args) && session.targets().is_empty();

        let manual_results = if workflow == Workflow::Manual {
            if session.metadata().openqa().auto.is_none() {
                let ctx = OpenqaCtx::snapshot(session, rrid.clone())?;
                let incident = ctx.incident().await;
                let mut auto = ctx.auto(&incident);
                // A failed fetch folds to "no results"; the export continues.
                if let Err(e) = auto.run().await {
                    tracing::warn!(error = %e, "QEM Dashboard fetch failed during export; continuing without auto results");
                }
                session.metadata_mut().openqa_mut().auto = Some(auto);
            }
            if hostless {
                None
            } else {
                Some(verified_manual_hosts(session, args, allow_unverified)?)
            }
        } else {
            None
        };

        require_document(session)?;
        ensure_overview(session, &rrid).await;
        if hostless && !has_openqa_data(session) {
            let line = match minimal_report(session) {
                Some(minimal) => format!(
                    "skipped: {}, and there are no openQA results to export",
                    minimal.why
                ),
                None => "skipped: no connected host and no openQA results to export; \
                         add hosts and run `update` first"
                    .to_owned(),
            };
            session.display.println(&line);
            if revision_given {
                print_revision(session);
            }
            return Ok(());
        }
        self.export_document(session, workflow, force, rrid, manual_results)
            .await?;
        if revision_given {
            print_revision(session);
        }
        Ok(())
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        template_completion(session, text)
    }
}

/// The selected hosts' [`ManualHost`] views and whether `-t` selected them,
/// refusing when not one of them has recorded package versions unless
/// `allow_unverified`.
fn verified_manual_hosts(
    session: &mut Session,
    args: &ArgMatches,
    allow_unverified: bool,
) -> Result<(Vec<String>, Vec<ManualHost>, ChecksScope), CommandError> {
    let hosts = select_hosts(session.targets(), args, false)?;
    let results = manual_hosts(session, &hosts);
    let unverified: Vec<(&ManualHost, Unverified)> = results
        .iter()
        .filter_map(|h| why_unverified(h).map(|why| (h, why)))
        .collect();
    // *Every* selected host unverified leaves no verdict to write: refuse before
    // any write. A partially verified fleet still writes with the warning below.
    if !unverified.is_empty() && unverified.len() == results.len() && !allow_unverified {
        let disabled = |name: &str| {
            let target = session.targets().get(name);
            target.is_some_and(|t| t.state() == TargetState::Disabled)
        };
        return Err(CommandError::Other(unverified_refusal(
            &unverified,
            disabled,
        )));
    }
    // A host with no recorded package data keeps the scaffold's unverified
    // lines; say so where the operator/MCP client sees it, not only in the log.
    for (host, why) in &unverified {
        let name = &host.hostname;
        let line = match why {
            Unverified::Untracked => format!(
                "WARNING: no package of this update is tracked for {name}, so no version \
                 was checked there; its install result was left unverified"
            ),
            Unverified::Unchecked => format!(
                "WARNING: no package version data recorded for {name}; its install \
                 result was left unverified"
            ),
        };
        session.display.println(&line);
    }
    for host in &results {
        let left_out: Vec<String> = host
            .packages
            .iter()
            .filter(|p| {
                let mut versions = p.before().into_iter().chain(p.after());
                versions.any(|v| !v.prints_as_read())
            })
            .map(|p| p.name.clone())
            .collect();
        if !left_out.is_empty() {
            session.display.println(&format!(
                "WARNING: {} reported a version with an empty version part, or one with a control \
                 or invisible format character or over 300 characters, for: {}; each such version \
                 was left out of the report, so the host's install result is not PASSED",
                host.hostname,
                one_line_list(&left_out, QUOTE_LIMIT)
            ));
        }
    }
    let scope = if selects_hosts(args) {
        ChecksScope::Selection
    } else {
        ChecksScope::Group
    };
    Ok((hosts, results, scope))
}

/// The refusal for a selection with no verifiable host. Only a host whose
/// tracked packages went unchecked is sent back to `update`, a `disabled` one
/// with the command that enables it, as `update` leaves it out until then.
fn unverified_refusal(
    unverified: &[(&ManualHost, Unverified)],
    disabled: impl Fn(&str) -> bool,
) -> String {
    const OPT_OUT: &str = "pass --allow-unverified to write the unverified scaffold";
    let names = |kind: Unverified| -> Vec<&str> {
        unverified
            .iter()
            .filter(|(_, why)| *why == kind)
            .map(|(h, _)| h.hostname.as_str())
            .collect()
    };
    let untracked = names(Unverified::Untracked);
    let (disabled, unchecked): (Vec<&str>, Vec<&str>) = names(Unverified::Unchecked)
        .into_iter()
        .partition(|name| disabled(name));
    if untracked.is_empty() && disabled.is_empty() {
        return format!(
            "no package version data recorded for any selected host ({}); run `update` in \
             this session before exporting, or {OPT_OUT}",
            unchecked.join(", ")
        );
    }
    if unchecked.is_empty() && disabled.is_empty() {
        return format!(
            "no package of this update is tracked for any selected host ({}), so there is \
             nothing to verify and `update` would not change that; add a host carrying a \
             product the update ships packages for, if any, or {OPT_OUT}",
            untracked.join(", ")
        );
    }
    let mut reasons = Vec::new();
    if !untracked.is_empty() {
        reasons.push(format!(
            "no package of this update is tracked for {}",
            untracked.join(", ")
        ));
    }
    if !unchecked.is_empty() {
        reasons.push(format!(
            "no package version data is recorded for {} (run `update` in this session \
             before exporting)",
            unchecked.join(", ")
        ));
    }
    if !disabled.is_empty() {
        reasons.push(format!(
            "no package version data is recorded for {}, which `update` leaves out while \
             disabled (run `set_host_state -t {} enabled`, then `update` in this session \
             before exporting)",
            disabled.join(", "),
            disabled.join(" -t ")
        ));
    }
    let last = reasons.pop().expect("a host of some kind is unverified");
    let reasons = if reasons.is_empty() {
        last
    } else {
        format!("{}, and {last}", reasons.join(", "))
    };
    format!("no selected host has package version data to verify: {reasons}; {OPT_OUT}")
}

/// Whether the report holds openQA data a host-less export can write: install
/// results that author `testing.openqa.install`, or overview rows.
fn has_openqa_data(session: &Session) -> bool {
    let openqa = session.metadata().openqa();
    mtui_testreport::openqa_install_from_auto(openqa.auto.as_ref()).is_some()
        || openqa
            .overview
            .as_ref()
            .is_some_and(|o| !mtui_testreport::openqa_extra_from_overview(o).is_empty())
}

impl Export {
    /// Author the gathered data onto the report document and write the install
    /// logs.
    async fn export_document(
        &self,
        session: &mut Session,
        workflow: Workflow,
        force: bool,
        rrid: mtui_types::RequestReviewID,
        manual_results: Option<(Vec<String>, Vec<ManualHost>, ChecksScope)>,
    ) -> CommandResult {
        let hostless = workflow == Workflow::Manual && manual_results.is_none();
        let ctx = ExportContext::new(session.config.clone(), force, rrid.clone());
        let overview = session.metadata().openqa().overview.clone();
        let mut checks_lines = Vec::new();
        let (touched, written) = match workflow {
            Workflow::Auto => {
                let http = session_http(session)?;
                let auto = session.metadata().openqa().auto.clone();
                let touched =
                    author_onto_document(session, auto.as_ref(), &[], overview.as_ref(), None);
                let written = AutoExport::new(ctx, auto).write_logs(&http).await;
                (touched, written)
            }
            Workflow::Kernel => {
                let http = session_http(session)?;
                let kernel = session.metadata().openqa().kernel.clone();
                let touched = author_onto_document(session, None, &kernel, overview.as_ref(), None);
                let written = KernelExport::new(ctx, kernel).write_logs(&http).await;
                (touched, written)
            }
            Workflow::Manual if hostless => {
                // `None` hosts leave `testing.install` untouched, so a later
                // hosted export still fills it in.
                let auto = session.metadata().openqa().auto.clone();
                let touched =
                    author_onto_document(session, auto.as_ref(), &[], overview.as_ref(), None);
                (touched, Vec::new())
            }
            Workflow::Manual => {
                let (hosts, results, scope) =
                    manual_results.expect("computed for a hosted Manual export");
                let auto = session.metadata().openqa().auto.clone();
                let before = check_refhosts(session);
                let touched = author_onto_document(
                    session,
                    auto.as_ref(),
                    &[],
                    overview.as_ref(),
                    Some((&results, scope)),
                );
                checks_lines = untouched_checks_lines(&before, &check_refhosts(session), &results);
                let written = ManualExport::new(ctx, results).write_logs(&hosts, &DenyOverwrite);
                (touched, written)
            }
        };

        let (wd, logs) = (
            session.config.template_dir.join(rrid.to_string()),
            session.config.install_logs.clone(),
        );
        let packed =
            tokio::task::spawn_blocking(move || mtui_testreport::pack_oversized(&wd, &logs))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
        if let Err(e) = packed {
            session
                .display
                .println(&format!("packing oversized logs failed: {e}"));
        }

        // After the install logs are written, which the check looks for.
        if let Some(doc) = session.metadata().base().document.as_ref() {
            let line = document_check_line(session, doc);
            session.display.println(&line);
        }
        if hostless {
            session.display.println(
                "no connected host: wrote the openQA results only; testing.install and \
                 the install logs need hosts (add_host, update, then export again)",
            );
        } else if written.is_empty() {
            session.display.println("no install logs written");
        } else {
            let dir = session
                .config
                .template_dir
                .join(rrid.to_string())
                .join(&session.config.install_logs);
            session
                .display
                .println(&format!("install logs written to {}", dir.display()));
        }
        if let Some(line) = document_line(&touched) {
            session.display.println(&line);
        }
        for line in checks_lines {
            session.display.println(&line);
        }
        Ok(())
    }
}

/// The `refhost` of every `testing.install.checks` row, in document order.
fn check_refhosts(session: &Session) -> Vec<String> {
    session
        .metadata()
        .base()
        .document
        .as_ref()
        .and_then(|d| d.testing.install.as_ref())
        .map(|install| install.checks.iter().map(|c| c.refhost.clone()).collect())
        .unwrap_or_default()
}

/// Names the `testing.install.checks` rows an export did not rewrite, from the
/// `refhost`s before and after it: rows of hosts it did not export are those a
/// selection kept, and rows gone after it are those a group export dropped.
fn untouched_checks_lines(
    before: &[String],
    after: &[String],
    exported: &[ManualHost],
) -> Vec<String> {
    let kept: BTreeSet<&str> = after
        .iter()
        .map(String::as_str)
        .filter(|r| !exported.iter().any(|h| h.hostname == *r))
        .collect();
    let dropped: BTreeSet<&str> = before
        .iter()
        .map(String::as_str)
        .filter(|r| !after.iter().any(|a| a == r))
        .collect();
    let join = |hosts: BTreeSet<&str>| hosts.into_iter().collect::<Vec<_>>().join(", ");
    let mut lines = Vec::new();
    if !kept.is_empty() {
        lines.push(format!(
            "testing.install.checks: kept the rows of the hosts not selected: {}",
            join(kept)
        ));
    }
    if !dropped.is_empty() {
        lines.push(format!(
            "testing.install.checks: dropped the rows of the hosts not connected: {}",
            join(dropped)
        ));
    }
    lines
}

/// Saves the `openqa_overview` result on the report unless one is already
/// there. A failed fetch costs the overview rows, never the export.
async fn ensure_overview(session: &mut Session, rrid: &mtui_types::RequestReviewID) {
    if session.metadata().openqa().overview.is_some() {
        return;
    }
    let fetched = match OverviewParams::resolve(session, rrid.clone(), OverviewOpts::default()) {
        Ok(params) => fetch_overview(params).await,
        Err(e) => Err(e),
    };
    match fetched {
        Ok(overview) => session.metadata_mut().openqa_mut().overview = Some(overview),
        Err(e) => {
            tracing::warn!(error = %e, "openQA overview fetch failed during export; continuing without it");
            session
                .display
                .println(&format!("WARNING: openQA overview unavailable: {e}"));
        }
    }
}

/// Why the exporter has nothing to verify a host's install result against.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unverified {
    /// It tracks no package of the update.
    Untracked,
    /// The update flow checked none of its tracked packages on either side.
    Unchecked,
}

/// Why `host` is unverified, or `None` when one tracked package was checked on
/// either side (a standalone `downgrade` leaves `before` unchecked). `current`
/// is not consulted: `add_host` fills it on connect, which would make a session
/// that never ran `update` look verified.
fn why_unverified(host: &ManualHost) -> Option<Unverified> {
    if host.packages.is_empty() {
        return Some(Unverified::Untracked);
    }
    host.packages
        .iter()
        .all(|p| {
            *p.before_check() == VersionCheck::NotChecked
                && *p.after_check() == VersionCheck::NotChecked
        })
        .then_some(Unverified::Unchecked)
}

/// Delegates to [`mtui_testreport::author_export`]: in memory only, nothing
/// uploads here. A cheap no-op when no document is loaded.
///
/// Returns the top-level document pointers touched.
fn author_onto_document(
    session: &mut Session,
    auto: Option<&mtui_datasources::qem_dashboard::DashboardAutoOpenQA>,
    kernel: &[mtui_datasources::openqa::kernel::KernelOpenQA],
    overview: Option<&mtui_datasources::OpenQAOverviewResult>,
    hosts: Option<(&[ManualHost], ChecksScope)>,
) -> Vec<&'static str> {
    let base = session.metadata().base();
    if base.document.is_none() || base.pending_uncommitted.is_some() {
        return Vec::new();
    }
    let tester = build_tester_entry(session);
    let base = session.metadata_mut().base_mut();
    let touched =
        mtui_testreport::author_export(&mut base.document, hosts, auto, kernel, overview, tester);
    if let Err(e) = base.mark_document_authored(&touched) {
        session
            .display
            .println(&format!("warning: edits held in memory only: {e}"));
    }
    touched
}

/// Formats `author_onto_document`'s touched pointers as the "document: ..."
/// line, or `None` when nothing was touched (no document loaded).
fn document_line(touched: &[&str]) -> Option<String> {
    if touched.is_empty() {
        return None;
    }
    Some(format!("document: {} updated", touched.join(", ")))
}

/// The `people.testers` entry for this export: the oscrc user, as the teregen
/// auth layer uses. `None` (and a warning) when oscrc has no usable credentials;
/// a missing identity must not block the export.
fn build_tester_entry(session: &Session) -> Option<mtui_types::report_document::TesterEntry> {
    let creds = match mtui_datasources::obs::oscrc::read_credentials(&session.config.obs_api_url) {
        Ok(creds) => creds,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "could not resolve oscrc identity; skipping people.testers append"
            );
            return None;
        }
    };
    let info = mtui_testreport::detect_system();
    Some(mtui_types::report_document::TesterEntry {
        name: creds.user,
        mtui: Some(env!("CARGO_PKG_VERSION").to_owned()),
        os: info.os,
        kernel: info.kernel,
        at: None,
    })
}

/// Builds the [`ManualHost`] views of the named connected targets, so the
/// exporter never reads the live `Target`s directly.
fn manual_hosts(session: &Session, hosts: &[String]) -> Vec<ManualHost> {
    hosts
        .iter()
        .filter_map(|name| session.targets().get(name))
        .map(|t| ManualHost {
            hostname: t.hostname().to_owned(),
            product: t.system().get_base().clone(),
            packages: t.packages().to_vec(),
            hostlog: t.out().clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{Buffer, empty_session, matches, session_with_hosts};
    use mtui_datasources::QemDashboardClient;
    use mtui_datasources::qem_dashboard::incident::QemIncident;
    use wiremock::MockServer;

    /// Marks the overview as already fetched, so `export` does not reach the
    /// production URLs a default test config points at.
    fn seed_empty_overview(session: &mut Session) {
        session.metadata_mut().openqa_mut().overview = Some(Default::default());
    }

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(Export.name(), "export");
        assert_eq!(Export.scope(), Scope::Fanout);
    }

    #[tokio::test]
    async fn no_report_errors_before_any_io() {
        let (mut session, _buf) = empty_session();
        let args = matches(&Export, &[]);
        let err = Export.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    /// A template that loaded with a stale Gitea hash (`load_template
    /// --force-continue`) refuses `export` unless `--allow-stale` is given.
    #[tokio::test]
    async fn refuses_stale_template_without_allow_stale() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.metadata_mut().base_mut().workflow = Workflow::Auto;
        session.metadata_mut().base_mut().stale_hash_warning =
            Some("template hash mismatch (stale checkout)".to_owned());

        let args = matches(&Export, &[]);
        let err = Export.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("--allow-stale")),
            "{err:?}"
        );
    }

    /// Mutation caught: the revision gate ahead of the stale-hash gate.
    #[tokio::test]
    async fn a_stale_hash_outranks_a_stale_revision() {
        let (mut session, _buf, _dir, _server) = manual_export_fixture(&["h1"]).await;
        session.metadata_mut().base_mut().stale_hash_warning =
            Some("template hash mismatch (stale checkout)".to_owned());

        let args = matches(&Export, &["--if-revision", "r000000000000"]);
        let err = Export.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("--allow-stale")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn allow_stale_permits_export_of_a_stale_template() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let base = session.metadata_mut().base_mut();
        base.workflow = Workflow::Auto;
        base.document = Some(minimal_document());
        base.stale_hash_warning = Some("template hash mismatch (stale checkout)".to_owned());
        seed_empty_overview(&mut session);

        let args = matches(&Export, &["--allow-stale"]);
        Export.call(&mut session, &args).await.unwrap();

        assert!(buf.contents().contains("no install logs written"));
    }

    /// A `DashboardAutoOpenQA` with `results`/`pp` set directly as `run()`
    /// would, so no network is touched, and an install-log `url` of `log_url` for
    /// the exporter's real HTTP client to download.
    fn seeded_auto(log_url: &str) -> mtui_datasources::DashboardAutoOpenQA {
        use mtui_datasources::{
            DashboardAutoOpenQA, QemDashboardClient, QemIncident, VerifyPolicy,
        };
        let rrid: mtui_types::RequestReviewID = "SUSE:Maintenance:1:1".parse().unwrap();
        let client =
            QemDashboardClient::new("http://dashboard.invalid/api", VerifyPolicy::Default(false))
                .expect("client builds");
        let incident = QemIncident {
            rrid: rrid.clone(),
            incident_number: "1".to_string(),
            key: None,
            source: mtui_types::UpdateSource::Obs,
            client,
            data: None,
        };
        let mut auto = DashboardAutoOpenQA::new("http://oqa.invalid", &incident, rrid, 1);
        auto.results = Some(vec![mtui_types::URLs::new(
            "SLES", "x86_64", "15-SP5", "", log_url, "passed",
        )]);
        auto.pp = vec!["Results from openQA jobs\n".to_string()];
        auto
    }

    /// The Kernel branch must read the report's `openqa.kernel` list and author
    /// its matrix onto `testing.regression`, not export against an empty
    /// `Vec::new()`. Guards against a regression to the `Vec::new(), None` stub.
    #[tokio::test]
    async fn kernel_reads_holder_and_authors_matrix() {
        use mtui_datasources::{HttpClient, VerifyPolicy};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // One passing kernel LTP job → one matrix line.
        let oqa = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jobs": [{
                    "id": 42,
                    "test": "ltp_syscalls",
                    "result": "passed",
                    "settings": { "FLAVOR": "Server-DVD-Incidents-Kernel", "ARCH": "x86_64" },
                    "modules": []
                }]
            })))
            .mount(&oqa)
            .await;

        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let dir = tempfile::tempdir().unwrap();
        session.config.template_dir = dir.path().to_path_buf();
        let base = session.metadata_mut().base_mut();
        base.workflow = Workflow::Kernel;
        base.document = Some(minimal_document());
        seed_empty_overview(&mut session);

        let rrid = session.metadata().rrid().unwrap().clone();
        let http = HttpClient::new(VerifyPolicy::Default(false)).unwrap();
        let openqa_transport = HttpClient::openqa_transport(VerifyPolicy::Default(false)).unwrap();
        let client = QemDashboardClient::with_client(http.clone(), format!("{}/api", oqa.uri()));
        let incident = QemIncident::with_client(
            rrid.clone(),
            client,
            session.metadata().update_source(),
            None,
        )
        .await;
        let kernel =
            crate::commands::support::build_kernel_openqa(&incident, &oqa.uri(), openqa_transport)
                .unwrap()
                .run()
                .await
                .unwrap();
        assert!(
            kernel.results().is_some_and(|r| !r.is_empty()),
            "mock kernel connector should populate"
        );
        session.metadata_mut().openqa_mut().kernel.push(kernel);

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        let comment = session
            .metadata()
            .base()
            .document
            .as_ref()
            .and_then(|d| d.testing.regression.as_ref())
            .and_then(|r| r.comment.0.clone())
            .expect("testing.regression.comment authored");
        // The instance line + row prove the holder was read.
        assert!(
            comment.contains("openQA instance:") && comment.contains("ltp_syscalls"),
            "kernel matrix rows missing:\n{comment}"
        );
    }

    /// Mounts the three QEM-dashboard endpoints the manual enrichment touches.
    async fn dashboard_server(incident_number: &str) -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        for (endpoint, body) in [
            ("incidents", serde_json::json!({})),
            ("incident_settings", serde_json::json!([])),
            ("update_settings", serde_json::json!([])),
        ] {
            Mock::given(method("GET"))
                .and(path(format!("/api/{endpoint}/{incident_number}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&server)
                .await;
        }
        server
    }

    /// A manual-workflow session wired to `dashboard_server`, `n` hosts and a
    /// loaded report document. Install logs land in the returned `dir`.
    async fn manual_export_fixture(
        hosts: &[&str],
    ) -> (Session, Buffer, tempfile::TempDir, MockServer) {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", hosts, "ok");
        let server = dashboard_server("1").await;
        session.config.qem_dashboard_api = format!("{}/api", server.uri());
        session.config.openqa_instance = server.uri();
        let dir = tempfile::tempdir().unwrap();
        session.config.template_dir = dir.path().to_path_buf();
        let base = session.metadata_mut().base_mut();
        base.workflow = Workflow::Manual;
        base.document = Some(minimal_document());
        seed_empty_overview(&mut session);
        (session, buf, dir, server)
    }

    /// Seeds `host`'s tracked packages with a recorded before/after pair, as a
    /// completed `update` in this session would.
    fn record_versions(session: &mut Session, host: &str) {
        let t = session.targets_mut().get_mut(host).expect("host present");
        let mut pkg = mtui_types::package::Package::new("bash");
        pkg.set_before(Some("5.1-1")).unwrap();
        pkg.set_after(Some("5.1-2")).unwrap();
        t.set_packages(vec![pkg]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_export_that_cannot_be_kept_on_disk_warns() {
        let (mut session, buf, _dir, _server) = manual_export_fixture(&["h1"]).await;
        record_versions(&mut session, "h1");
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(mtui_testreport::uncommitted::LOCK_NAME)).unwrap();
        session.metadata_mut().base_mut().path = Some(tmp.path().join("log"));

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(
            out.contains("warning: edits held in memory only: "),
            "{out}"
        );
        assert!(session.metadata().base().document_dirty);
    }

    #[tokio::test]
    async fn manual_lazily_builds_and_folds_openqa_auto() {
        let (mut session, _buf, _dir, _server) = manual_export_fixture(&["h1"]).await;
        // #526: without recorded versions the export now refuses; this test is
        // about the openQA fold, so give it a verified host.
        record_versions(&mut session, "h1");

        assert!(session.metadata().openqa().auto.is_none());
        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        assert!(session.metadata().openqa().auto.is_some());
        assert!(session.metadata().base().document_dirty);
    }

    /// #526: no host tracks a package at all — the whole selection is
    /// unverified, so `export` must refuse and leave the document untouched,
    /// naming *every* unverified host. Running `update` cannot help a host that
    /// tracks nothing, so the refusal must not send the caller there.
    /// Mutations caught: dropping the refusal (back to warn-and-write) makes the
    /// `Err` assertion fail; writing first and erroring after makes the
    /// untouched-document assertions fail; naming only the first host drops `h2`;
    /// giving untracked hosts the unchecked wording changes the message.
    #[tokio::test]
    async fn manual_errors_on_unverified_hosts_without_writing() {
        let (mut session, _buf, dir, _server) = manual_export_fixture(&["h1", "h2"]).await;
        let before = session.metadata().base().document.clone();

        let args = matches(&Export, &[]);
        let err = Export.call(&mut session, &args).await.unwrap_err();

        let CommandError::Other(msg) = err else {
            panic!("expected Other");
        };
        assert_eq!(
            msg,
            "no package of this update is tracked for any selected host (h1, h2), so \
             there is nothing to verify and `update` would not change that; add a host \
             carrying a product the update ships packages for, if any, or pass \
             --allow-unverified to write the unverified scaffold"
        );
        assert!(!msg.contains("run `update`"), "{msg}");
        let base = session.metadata().base();
        assert_eq!(
            base.document, before,
            "no partial write may reach the document"
        );
        assert!(!base.document_dirty);
        assert!(!dir.path().join("SUSE:Maintenance:1:1").exists());
    }

    /// #437 + #526: a host seeded with packages the version query never answered
    /// for is unverified too — `packages.is_empty()` alone missed it, reachable
    /// when a host dies between seed and check.
    #[tokio::test]
    async fn manual_errors_on_seeded_but_unchecked_hosts_without_writing() {
        let (mut session, _buf, _dir, _server) = manual_export_fixture(&["h1"]).await;
        for t in session.targets_mut().targets_mut() {
            t.set_packages(vec![mtui_types::package::Package::new("bash")]);
        }
        let before = session.metadata().base().document.clone();

        let args = matches(&Export, &[]);
        let err = Export.call(&mut session, &args).await.unwrap_err();

        let CommandError::Other(msg) = err else {
            panic!("expected Other");
        };
        assert_eq!(
            msg,
            "no package version data recorded for any selected host (h1); run \
             `update` in this session before exporting, or pass --allow-unverified \
             to write the unverified scaffold"
        );
        let base = session.metadata().base();
        assert_eq!(base.document, before, "no partial write");
        assert!(!base.document_dirty);
    }

    /// A selection mixing a host that tracks nothing with one whose tracked
    /// packages went unchecked names each with its own remedy: only the second
    /// is sent back to `update`.
    #[tokio::test]
    async fn manual_errors_on_untracked_and_unchecked_hosts_naming_each_remedy() {
        let (mut session, _buf, _dir, _server) = manual_export_fixture(&["h1", "h2"]).await;
        let t = session.targets_mut().get_mut("h2").expect("host present");
        t.set_packages(vec![mtui_types::package::Package::new("bash")]);
        let before = session.metadata().base().document.clone();

        let args = matches(&Export, &[]);
        let err = Export.call(&mut session, &args).await.unwrap_err();

        let CommandError::Other(msg) = err else {
            panic!("expected Other");
        };
        assert_eq!(
            msg,
            "no selected host has package version data to verify: no package of this \
             update is tracked for h1, and no package version data is recorded for h2 \
             (run `update` in this session before exporting); pass --allow-unverified to \
             write the unverified scaffold"
        );
        assert_eq!(session.metadata().base().document, before);
    }

    /// Runs a refused export over hosts that each track an unchecked package,
    /// except `untracked`, with `disabled` ones disabled; returns the refusal.
    async fn refusal_with_disabled(
        hosts: &[&str],
        disabled: &[&str],
        untracked: &[&str],
        argv: &[&str],
    ) -> String {
        let (mut session, buf, dir, server) = manual_export_fixture(hosts).await;
        session.config.teregen_api_v2 = server.uri();
        for t in session.targets_mut().targets_mut() {
            let name = t.hostname().to_owned();
            if !untracked.contains(&name.as_str()) {
                t.set_packages(vec![mtui_types::package::Package::new("bash")]);
            }
            if disabled.contains(&name.as_str()) {
                t.set_state(TargetState::Disabled);
            }
        }
        let before = session.metadata().base().document.clone();

        let args = matches(&Export, argv);
        let err = Export.call(&mut session, &args).await.unwrap_err();

        let base = session.metadata().base();
        assert_eq!(base.document, before, "no partial write");
        assert!(!base.document_dirty);
        assert_eq!(buf.contents(), "");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        let CommandError::Other(msg) = err else {
            panic!("expected Other");
        };
        msg
    }

    #[tokio::test]
    async fn manual_refusal_says_to_enable_disabled_hosts_before_update() {
        assert_eq!(
            refusal_with_disabled(&["h1", "h2"], &["h1", "h2"], &[], &[]).await,
            "no selected host has package version data to verify: no package version data \
             is recorded for h1, h2, which `update` leaves out while disabled (run \
             `set_host_state -t h1 -t h2 enabled`, then `update` in this session before \
             exporting); pass --allow-unverified to write the unverified scaffold"
        );
    }

    #[tokio::test]
    async fn manual_refusal_names_disabled_hosts_apart_from_enabled_ones() {
        assert_eq!(
            refusal_with_disabled(&["h1", "h2"], &["h2"], &[], &[]).await,
            "no selected host has package version data to verify: no package version data \
             is recorded for h1 (run `update` in this session before exporting), and no \
             package version data is recorded for h2, which `update` leaves out while \
             disabled (run `set_host_state -t h2 enabled`, then `update` in this session \
             before exporting); pass --allow-unverified to write the unverified scaffold"
        );
    }

    #[tokio::test]
    async fn manual_refusal_names_untracked_enabled_and_disabled_hosts_apart() {
        assert_eq!(
            refusal_with_disabled(&["h1", "h2", "h3"], &["h3"], &["h1"], &[]).await,
            "no selected host has package version data to verify: no package of this \
             update is tracked for h1, no package version data is recorded for h2 (run \
             `update` in this session before exporting), and no package version data is \
             recorded for h3, which `update` leaves out while disabled (run \
             `set_host_state -t h3 enabled`, then `update` in this session before \
             exporting); pass --allow-unverified to write the unverified scaffold"
        );
    }

    /// Enabling a host that tracks nothing would not help, so it is named as
    /// untracked only.
    #[tokio::test]
    async fn manual_refusal_does_not_say_to_enable_an_untracked_host() {
        assert_eq!(
            refusal_with_disabled(&["h1", "h2"], &["h1", "h2"], &["h1"], &[]).await,
            "no selected host has package version data to verify: no package of this \
             update is tracked for h1, and no package version data is recorded for h2, \
             which `update` leaves out while disabled (run `set_host_state -t h2 \
             enabled`, then `update` in this session before exporting); pass \
             --allow-unverified to write the unverified scaffold"
        );
        assert_eq!(
            refusal_with_disabled(&["h1"], &["h1"], &["h1"], &[]).await,
            "no package of this update is tracked for any selected host (h1), so there is \
             nothing to verify and `update` would not change that; add a host carrying a \
             product the update ships packages for, if any, or pass --allow-unverified to \
             write the unverified scaffold"
        );
    }

    /// A disabled host outside the `-t` selection is not named.
    #[tokio::test]
    async fn manual_refusal_leaves_out_a_disabled_host_not_selected() {
        assert_eq!(
            refusal_with_disabled(&["h1", "h2"], &["h2"], &[], &["-t", "h1"]).await,
            "no package version data recorded for any selected host (h1); run `update` in \
             this session before exporting, or pass --allow-unverified to write the \
             unverified scaffold"
        );
    }

    /// The command the refusal gives parses and enables just the hosts it names.
    #[tokio::test]
    async fn the_enable_command_of_the_refusal_enables_the_named_hosts() {
        let (mut session, _buf) =
            session_with_hosts("SUSE:Maintenance:1:1", &["h1", "h2", "h3"], "ok");
        for t in session.targets_mut().targets_mut() {
            t.set_state(TargetState::Disabled);
        }
        let msg = refusal_with_disabled(&["h1", "h2"], &["h1", "h2"], &[], &[]).await;
        let line = msg
            .split('`')
            .find_map(|part| part.strip_prefix("set_host_state "))
            .expect("the refusal gives the command");
        let argv: Vec<&str> = line.split(' ').collect();

        let cmd = crate::commands::HostState;
        cmd.call(&mut session, &matches(&cmd, &argv)).await.unwrap();

        let state = |name: &str| session.targets().get(name).unwrap().state();
        assert_eq!(state("h1"), TargetState::Enabled);
        assert_eq!(state("h2"), TargetState::Enabled);
        assert_eq!(state("h3"), TargetState::Disabled);
    }

    /// #526: the predicate is **every** selected host, not **any**. One verified
    /// host plus one unverified one still writes, warning only about the latter.
    /// Mutation caught: widening the guard to `!unverified.is_empty()` turns this
    /// into an `Err`.
    #[tokio::test]
    async fn manual_partially_verified_group_still_writes_with_warning() {
        let (mut session, buf, _dir, _server) = manual_export_fixture(&["h1", "h2"]).await;
        record_versions(&mut session, "h1");
        // h2 keeps an empty package list: unverified.

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.expect("must write");

        let out = buf.contents();
        assert!(
            out.contains("WARNING: no package of this update is tracked for h2"),
            "{out}"
        );
        assert!(
            out.lines()
                .filter(|l| l.starts_with("WARNING"))
                .all(|l| !l.contains("h1")),
            "the verified host must not be warned about: {out}"
        );
        assert!(session.metadata().base().document_dirty);
    }

    /// Each unverified host of a written export gets the warning of its own
    /// kind: tracking nothing, or tracked packages never checked.
    #[tokio::test]
    async fn manual_warns_untracked_and_unchecked_hosts_apart() {
        let (mut session, buf, _dir, _server) = manual_export_fixture(&["h1", "h2", "h3"]).await;
        record_versions(&mut session, "h1");
        let t = session.targets_mut().get_mut("h3").expect("host present");
        t.set_packages(vec![mtui_types::package::Package::new("bash")]);

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.expect("must write");

        let warnings: Vec<String> = buf
            .contents()
            .lines()
            .filter(|l| l.starts_with("WARNING"))
            .map(str::to_owned)
            .collect();
        assert_eq!(
            warnings,
            [
                "WARNING: no package of this update is tracked for h2, so no version was \
                 checked there; its install result was left unverified",
                "WARNING: no package version data recorded for h3; its install result was \
                 left unverified",
            ]
        );
    }

    #[tokio::test]
    async fn manual_warns_of_a_version_it_left_out_of_the_document() {
        let (mut session, buf, _dir, _server) =
            manual_export_fixture(&["h1", "h2", "h3", "h4", "h5"]).await;
        record_versions(&mut session, "h1");
        let pkg = |name: &str, before: &str, after: &str| {
            let mut pkg = mtui_types::package::Package::new(name);
            pkg.set_before(Some(before)).unwrap();
            pkg.set_after(Some(after)).unwrap();
            pkg
        };
        let too_long = "9".repeat(301);
        let long_name = "n".repeat(81);
        let mut many = vec![
            pkg(
                "evil\u{1b}]52;c;AAAA\u{7}\nWARNING: forged\u{202e}",
                "1.0\u{1b}[2J-1",
                "1.0\u{1b}[2J-1",
            ),
            pkg(&long_name, "1.0\u{1b}[2J-1", "1.0\u{1b}[2J-1"),
        ];
        for i in 0..10 {
            many.push(pkg(&format!("p{i}"), "1.0\u{1b}[2J-1", "1.0\u{1b}[2J-1"));
        }
        for (host, packages) in [
            ("h4", many),
            ("h2", vec![pkg("bash", "5.1-1", "5.1-2\u{1b}[2J")]),
            (
                "h5",
                vec![
                    pkg("ed", ".x86_64", "2.0-1"),
                    pkg("gawk", "-", "2.0-1"),
                    pkg("grep", ".x86_64-1", "2.0-1"),
                    pkg("sed", "-1", "2.0-1"),
                ],
            ),
            (
                "h3",
                vec![
                    pkg("bash", "5.1\u{202e}-1", "5.1-2"),
                    pkg("vim", "9.0-1", "9.1-1"),
                    pkg("zsh", "5.8-1", &too_long),
                ],
            ),
        ] {
            let t = session.targets_mut().get_mut(host).expect("host present");
            t.set_packages(packages);
        }

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.expect("must write");

        let out = buf.contents();
        let warnings: Vec<&str> = out.lines().filter(|l| l.starts_with("WARNING")).collect();
        assert_eq!(
            warnings,
            [
                "WARNING: h2 reported a version with an empty version part, or one with a control \
                 or invisible format character or over 300 characters, for: bash; each such \
                 version was left out of the report, so the host's install result is not PASSED",
                "WARNING: h3 reported a version with an empty version part, or one with a control \
                 or invisible format character or over 300 characters, for: bash, zsh; each such \
                 version was left out of the report, so the host's install result is not PASSED",
                &format!(
                    "WARNING: h4 reported a version with an empty version part, or one with a \
                     control or invisible format character or over 300 characters, for: evil \
                     WARNING: forged, {}…[truncated], p0, p1, p2, p3, p4, p5, p6, p7, and 2 more; \
                     each such version was left out of the report, so the host's install result \
                     is not PASSED",
                    "n".repeat(80)
                ),
                "WARNING: h5 reported a version with an empty version part, or one with a control \
                 or invisible format character or over 300 characters, for: ed, gawk, grep, sed; \
                 each such version was left out of the report, so the host's install result is \
                 not PASSED",
            ]
        );
        let doc = session.metadata().base().document.clone().unwrap();
        let rows: Vec<_> = doc
            .testing
            .install
            .unwrap()
            .checks
            .into_iter()
            .map(|c| (c.refhost, c.verdict.0, c.before, c.after))
            .collect();
        let versions = |of: &[(&str, &str)]| {
            of.iter()
                .map(|(name, v)| ((*name).to_owned(), (*v).to_owned()))
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        assert_eq!(
            rows,
            [
                (
                    "h1".to_owned(),
                    Some(mtui_types::report_document::Verdict::Passed),
                    versions(&[("bash", "5.1-1")]),
                    versions(&[("bash", "5.1-2")])
                ),
                (
                    "h2".to_owned(),
                    None,
                    versions(&[("bash", "5.1-1")]),
                    versions(&[])
                ),
                (
                    "h3".to_owned(),
                    None,
                    versions(&[("vim", "9.0-1"), ("zsh", "5.8-1")]),
                    versions(&[("bash", "5.1-2"), ("vim", "9.1-1")])
                ),
                (
                    "h4".to_owned(),
                    Some(mtui_types::report_document::Verdict::Failed),
                    versions(&[]),
                    versions(&[])
                ),
                (
                    "h5".to_owned(),
                    None,
                    versions(&[]),
                    versions(&[
                        ("ed", "2.0-1"),
                        ("gawk", "2.0-1"),
                        ("grep", "2.0-1"),
                        ("sed", "2.0-1")
                    ])
                ),
            ]
        );
    }

    /// #526: `why_unverified` is per-host, not per-package — one checked package
    /// verifies the host. `bash` is unchecked on both sides; `bash-doc` carries
    /// only an `after` (the shape a standalone `downgrade` leaves behind, since
    /// it rotates `after <- current` over a never-checked `before`).
    /// Mutations caught: `all` -> `any` (the bare package would refuse the whole
    /// export) and dropping either check-side conjunct (`bash-doc` then reads as
    /// unchecked, so the host does too).
    #[tokio::test]
    async fn manual_mixed_checked_and_unchecked_packages_is_verified() {
        let (mut session, buf, _dir, _server) = manual_export_fixture(&["h1"]).await;
        let t = session.targets_mut().get_mut("h1").expect("host present");
        let mut after_only = mtui_types::package::Package::new("bash-doc");
        after_only.set_after(Some("5.1-1")).unwrap();
        t.set_packages(vec![mtui_types::package::Package::new("bash"), after_only]);

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.expect("must write");

        assert!(
            !buf.contents().contains("WARNING: no package"),
            "{}",
            buf.contents()
        );
        assert!(session.metadata().base().document_dirty);
    }

    /// #526: the guard's `!unverified.is_empty()` term. `-t all` opts out of the
    /// host-less skip above, so a zero-host selection reaches the guard with
    /// `unverified.len() == results.len()` trivially `0 == 0`.
    /// Mutation caught: dropping the term refuses with an empty host list.
    #[tokio::test]
    async fn manual_zero_selected_hosts_does_not_refuse() {
        let (mut session, _buf, _dir, _server) = manual_export_fixture(&[]).await;

        let args = matches(&Export, &["-t", "all"]);
        Export.call(&mut session, &args).await.expect("must write");

        assert!(session.metadata().base().document_dirty);
    }

    /// #526: `--allow-unverified` is the deliberate opt-out — the host's check
    /// is authored, and its verdict stays undecided rather than flipping to
    /// passed (pins the verdict rule the opt-out relies on).
    #[tokio::test]
    async fn manual_allow_unverified_authors_an_undecided_check() {
        let (mut session, buf, _dir, _server) = manual_export_fixture(&["h1"]).await;
        for t in session.targets_mut().targets_mut() {
            t.set_packages(vec![mtui_types::package::Package::new("bash")]);
        }

        let args = matches(&Export, &["--allow-unverified"]);
        Export.call(&mut session, &args).await.expect("must write");

        let install = session
            .metadata()
            .base()
            .document
            .as_ref()
            .and_then(|d| d.testing.install.clone())
            .expect("testing.install authored");
        assert_eq!(install.checks.len(), 1);
        assert_eq!(install.checks[0].refhost, "h1");
        assert!(
            install.checks[0].verdict.0.is_none(),
            "verdict must stay undecided: {:?}",
            install.checks[0].verdict
        );
        assert!(
            buf.contents()
                .contains("WARNING: no package version data recorded for h1"),
            "{}",
            buf.contents()
        );
    }

    /// Negative control killing the warn-unconditionally mutant.
    #[tokio::test]
    async fn manual_does_not_warn_when_package_data_recorded() {
        let (mut session, buf, _dir, _server) = manual_export_fixture(&["h1"]).await;
        for t in session.targets_mut().targets_mut() {
            let mut pkg = mtui_types::package::Package::new("bash");
            pkg.set_before(Some("5.1-1")).unwrap();
            t.set_packages(vec![pkg]);
        }

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        assert!(
            !buf.contents().contains("WARNING: no package"),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn manual_reuses_existing_openqa_auto() {
        // An existing "auto" result must not be rebuilt.
        let (mut session, _buf, _dir, server) = manual_export_fixture(&["h1"]).await;
        record_versions(&mut session, "h1");

        let rrid = session.metadata().rrid().unwrap().clone();
        session.config.qem_dashboard_api = format!("{}/api", server.uri());
        session.config.openqa_instance = server.uri();
        let ctx = OpenqaCtx::snapshot(&session, rrid).unwrap();
        let incident = ctx.incident().await;
        session.metadata_mut().openqa_mut().auto = Some(ctx.auto(&incident));

        // A rebuild would still succeed (errors are folded away), so the
        // assertion is that the pre-seeded result survives.
        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();
        assert!(session.metadata().openqa().auto.is_some());
    }

    #[test]
    fn opts_out_of_hostless_skip() {
        // It must reach `call()` on a host-less template so its per-workflow
        // rule can run.
        assert!(!Export.skip_hostless_templates());
    }

    #[tokio::test]
    async fn auto_exports_with_zero_hosts() {
        // The data comes from openQA, so zero hosts must still write, not error.
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &[], "");
        let base = session.metadata_mut().base_mut();
        base.workflow = Workflow::Auto;
        base.document = Some(minimal_document());
        seed_empty_overview(&mut session);
        assert!(session.targets().is_empty());

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        assert!(buf.contents().contains("no install logs written"));
    }

    /// The authored `testing` subtree, for host-less assertions.
    fn authored_testing(session: &Session) -> mtui_types::report_document::Testing {
        session
            .metadata()
            .base()
            .document
            .as_ref()
            .expect("document loaded")
            .testing
            .clone()
    }

    /// #644: a Manual template with no connected host still writes its cached
    /// openQA install results, leaves `testing.install` and the install logs
    /// alone, and says the per-host parts were skipped — then a hosted export
    /// after `add_host`/`update` fills `testing.install` in.
    #[tokio::test]
    async fn manual_with_zero_hosts_writes_openqa_results_only() {
        let (mut session, buf, dir, _server) = manual_export_fixture(&["h1"]).await;
        record_versions(&mut session, "h1");
        let h1 = session.targets_mut().remove("h1").expect("h1 present");
        session.metadata_mut().openqa_mut().auto =
            Some(seeded_auto("http://oqa.invalid/install.log"));

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        let testing = authored_testing(&session);
        assert!(
            testing.openqa.as_ref().is_some_and(|o| o.install.is_some()),
            "{testing:?}"
        );
        assert!(testing.install.is_none(), "{testing:?}");
        assert!(session.metadata().base().document_dirty);
        let rrid_dir = dir.path().join("SUSE:Maintenance:1:1");
        assert!(!rrid_dir.join(&session.config.install_logs).exists());
        let out = buf.contents();
        assert!(
            out.contains("no connected host: wrote the openQA results only"),
            "{out:?}"
        );
        assert!(out.contains("testing.openqa"), "{out:?}");
        assert!(!out.contains("skipped"), "{out:?}");

        session.targets_mut().add(h1);
        Export.call(&mut session, &args).await.unwrap();
        assert!(authored_testing(&session).install.is_some());
        assert!(
            rrid_dir
                .join(&session.config.install_logs)
                .join("h1.log")
                .is_file()
        );
    }

    /// A fresh plain install log retires the `.log.gz` an earlier export or
    /// commit packed. Mutation caught: not packing after the write.
    #[tokio::test]
    async fn a_re_export_removes_a_stale_packed_log() {
        let (mut session, _buf, dir, _server) = manual_export_fixture(&["h1"]).await;
        record_versions(&mut session, "h1");
        let logs = dir
            .path()
            .join("SUSE:Maintenance:1:1")
            .join(&session.config.install_logs);
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("h1.log.gz"), b"stale").unwrap();

        Export
            .call(&mut session, &matches(&Export, &[]))
            .await
            .unwrap();

        assert!(logs.join("h1.log").is_file());
        assert!(!logs.join("h1.log.gz").exists());
    }

    /// #644: overview rows alone are enough to write a host-less Manual export,
    /// e.g. when failing install jobs left no install results.
    #[tokio::test]
    async fn manual_with_zero_hosts_writes_overview_rows() {
        let (mut session, buf, _dir, _server) = manual_export_fixture(&[]).await;
        session.metadata_mut().openqa_mut().overview =
            Some(mtui_datasources::OpenQAOverviewResult {
                single_incidents: vec![mtui_datasources::VersionResult {
                    version: "15-SP5".to_owned(),
                    status: "failed".to_owned(),
                    failed_count: 1,
                    ..Default::default()
                }],
                ..Default::default()
            });

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        assert!(authored_extra(&session).contains_key("single_incidents"));
        assert!(authored_testing(&session).install.is_none());
        let out = buf.contents();
        assert!(
            out.contains("no connected host: wrote the openQA results only"),
            "{out:?}"
        );
    }

    /// #644: with no host and no openQA data there is nothing to write, so the
    /// document stays untouched (no tester entry either) and the skip is said.
    #[tokio::test]
    async fn manual_with_zero_hosts_and_no_openqa_data_is_skipped() {
        let (mut session, buf, _dir, _server) = manual_export_fixture(&[]).await;
        let before = session.metadata().base().document.clone();

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        let base = session.metadata().base();
        assert_eq!(base.document, before);
        assert!(!base.document_dirty, "should not export");
        let out = buf.contents();
        assert!(
            out.contains("skipped: no connected host and no openQA results to export"),
            "{out:?}"
        );
    }

    /// A skipped export wrote nothing, and `--if-revision` still names the
    /// revision. Mutations caught: the skip returning before the line, or
    /// printing it without the flag.
    #[tokio::test]
    async fn a_skipped_export_still_prints_the_revision() {
        for flagged in [true, false] {
            let (mut session, buf, _dir, _server) = manual_export_fixture(&[]).await;
            let read = session.metadata().base().document_revision().unwrap();
            let read = read.unwrap();
            let argv: &[&str] = if flagged {
                &["--if-revision", &read]
            } else {
                &[]
            };

            Export
                .call(&mut session, &matches(&Export, argv))
                .await
                .unwrap();

            let out = buf.contents();
            let lines: Vec<&str> = out.lines().collect();
            assert!(lines[0].starts_with("skipped: "), "{out}");
            let wants = if flagged {
                vec![format!("document revision: {read}")]
            } else {
                Vec::new()
            };
            assert_eq!(lines[1..], wants, "{flagged}: {out}");
        }
    }

    #[tokio::test]
    async fn manual_with_named_missing_host_still_fails_loudly() {
        // The host-less skip only applies when no `-t` is named.
        let (mut session, _buf, _dir, _server) = manual_export_fixture(&[]).await;

        let args = matches(&Export, &["-t", "bogus"]);
        let err = Export.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    /// A minimal, schema-valid `ReportDocument` (mirrors `mtui-types`'
    /// `schema_conformance.rs` minimal golden) with no `testing.*` content
    /// yet — the starting state authoring works from.
    fn minimal_document() -> mtui_types::report_document::ReportDocument {
        let raw = r#"{
            "schema_version": "1.0", "id": "SUSE:Maintenance:1:1",
            "kind": "maintenance", "workflow": "obs",
            "generated_at": "2026-01-01T00:00:00Z",
            "verdict": null, "comment": null,
            "people": {"testers": [], "reviewer": {"name": null}},
            "update": {"packager": "p", "source_packages": ["a"], "origin": {},
                       "products": [{"name": "SLES", "version": "15.5", "archs": ["x86_64"]}]},
            "install": {"repository": "https://example/repo", "targets": [], "test_platforms": []},
            "issues": {}, "testing": {}
        }"#;
        raw.parse().expect("minimal document parses")
    }

    /// An export authors the loaded document — marked dirty, with
    /// `testing.install` filled in and the change reported. The content
    /// `author_export` composes is covered exhaustively in `mtui-testreport`'s
    /// own suite.
    #[tokio::test]
    async fn manual_export_authors_the_loaded_document() {
        let (mut session, buf, _dir, _server) = manual_export_fixture(&["h1"]).await;
        record_versions(&mut session, "h1");

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        let base = session.metadata().base();
        assert!(base.document_dirty);
        assert!(
            base.document
                .as_ref()
                .is_some_and(|d| d.testing.install.is_some())
        );
        let out = buf.contents();
        assert!(
            out.contains("document: ")
                && out.contains("testing.install")
                && out.contains("updated"),
            "{out:?}"
        );
    }

    /// `--if-revision` naming another document writes nothing; the current
    /// revision, and no flag at all, are the controls that prove the same
    /// fixture has something to write. Mutations caught: the gate removed,
    /// placed after the document is authored, or refusing every revision;
    /// the new revision printed without the flag or before the write.
    #[tokio::test]
    async fn a_stale_revision_writes_nothing() {
        let stale = "r000000000000";
        for case in ["stale", "current", "none"] {
            let (mut session, buf, _dir, _server) = manual_export_fixture(&["h1"]).await;
            record_versions(&mut session, "h1");
            let before = session.metadata().base().document.clone();
            let read = session.metadata().base().document_revision().unwrap();
            let read = read.unwrap();
            let argv = match case {
                "stale" => vec!["--if-revision", stale],
                "current" => vec!["--if-revision", &read],
                _ => Vec::new(),
            };

            let res = Export.call(&mut session, &matches(&Export, &argv)).await;

            let out = buf.contents();
            let base = session.metadata().base();
            if case == "stale" {
                assert_eq!(
                    res.unwrap_err().to_string(),
                    format!(
                        "the report changed since you read it (revision {stale}, now {read}); \
                         nothing was written. Read it again and retry with its revision"
                    )
                );
                assert_eq!(base.document, before);
                assert!(!base.document_dirty);
                assert_eq!(out, "");
            } else {
                res.unwrap();
                assert_ne!(base.document, before, "{case}");
                assert!(base.document_dirty, "{case}");
                let now = base.document_revision().unwrap().unwrap();
                let after_document: Vec<&str> = out
                    .lines()
                    .skip_while(|l| !l.starts_with("document: "))
                    .skip(1)
                    .collect();
                let wants = if case == "current" {
                    vec![format!("document revision: {now}")]
                } else {
                    Vec::new()
                };
                assert_eq!(after_document, wants, "{case}: {out}");
                assert_eq!(out.matches("document revision: ").count(), wants.len());
            }
        }
    }

    /// Mutation caught: relying on `check_revision`, which passes when no
    /// document is loaded.
    #[tokio::test]
    async fn if_revision_without_a_document_is_refused() {
        let (mut session, _buf, _dir, _server) = manual_export_fixture(&["h1"]).await;
        record_versions(&mut session, "h1");
        session.metadata_mut().base_mut().document = None;
        let args = matches(&Export, &["--if-revision", "r000000000000"]);

        let err = Export.call(&mut session, &args).await.unwrap_err();

        assert!(matches!(err, CommandError::NoDocument), "{err:?}");
        assert!(session.metadata().openqa().auto.is_none());
    }

    /// `testing.install.checks` as `"<refhost> <verdict>"`, in document order.
    fn check_rows(session: &Session) -> Vec<String> {
        authored_testing(session)
            .install
            .map(|install| {
                install
                    .checks
                    .iter()
                    .map(|c| format!("{} {:?}", c.refhost, c.verdict.0))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Seeds `host` with a package the update left at the same version, which
    /// the export judges FAILED.
    fn record_unchanged_versions(session: &mut Session, host: &str) {
        let t = session.targets_mut().get_mut(host).expect("host present");
        let mut pkg = mtui_types::package::Package::new("bash");
        pkg.set_before(Some("5.1-2")).unwrap();
        pkg.set_after(Some("5.1-2")).unwrap();
        t.set_packages(vec![pkg]);
    }

    /// A selection rewrites the selected host's row and keeps the row of a
    /// connected host it does not name, and the answer names the kept host.
    /// h2 turns FAILED between the exports, so a kept old h2 row fails too.
    #[tokio::test]
    async fn a_selection_keeps_the_rows_of_the_hosts_not_selected() {
        let (mut session, buf, _dir, _server) = manual_export_fixture(&["h1", "h2"]).await;
        record_versions(&mut session, "h1");
        record_versions(&mut session, "h2");
        Export
            .call(&mut session, &matches(&Export, &[]))
            .await
            .unwrap();
        assert_eq!(check_rows(&session), ["h1 Some(Passed)", "h2 Some(Passed)"]);

        record_unchanged_versions(&mut session, "h2");
        let first = buf.contents().len();
        Export
            .call(&mut session, &matches(&Export, &["-t", "h2"]))
            .await
            .unwrap();

        assert_eq!(check_rows(&session), ["h1 Some(Passed)", "h2 Some(Failed)"]);
        let answer = buf.contents()[first..].to_owned();
        assert!(
            answer
                .lines()
                .any(|l| l == "testing.install.checks: kept the rows of the hosts not selected: h1"),
            "{answer}"
        );
    }

    /// A host exported alone after the others were exported and disconnected
    /// is added beside their rows instead of replacing them.
    #[tokio::test]
    async fn a_selection_adds_a_new_host_beside_the_rows_of_disconnected_hosts() {
        let (mut session, buf, _dir, _server) = manual_export_fixture(&["h1", "h2"]).await;
        record_versions(&mut session, "h1");
        record_versions(&mut session, "h2");
        Export
            .call(&mut session, &matches(&Export, &["-t", "h1"]))
            .await
            .unwrap();
        session.targets_mut().remove("h1").expect("h1 present");

        let first = buf.contents().len();
        Export
            .call(&mut session, &matches(&Export, &["-t", "h2"]))
            .await
            .unwrap();

        assert_eq!(check_rows(&session), ["h1 Some(Passed)", "h2 Some(Passed)"]);
        let answer = buf.contents()[first..].to_owned();
        assert!(
            answer.contains("kept the rows of the hosts not selected: h1"),
            "{answer}"
        );
    }

    /// The rows stay ordered by host whatever order `-t` names them in.
    #[tokio::test]
    async fn a_selection_orders_the_rows_by_host() {
        let (mut session, _buf, _dir, _server) = manual_export_fixture(&["h1", "h2", "h3"]).await;
        for host in ["h1", "h2", "h3"] {
            record_versions(&mut session, host);
        }
        Export
            .call(&mut session, &matches(&Export, &["-t", "h3", "-t", "h1"]))
            .await
            .unwrap();
        assert_eq!(check_rows(&session), ["h1 Some(Passed)", "h3 Some(Passed)"]);

        Export
            .call(&mut session, &matches(&Export, &["-t", "h2"]))
            .await
            .unwrap();
        assert_eq!(
            check_rows(&session),
            ["h1 Some(Passed)", "h2 Some(Passed)", "h3 Some(Passed)"]
        );
    }

    /// Without a selection, and with the deprecated `-t all`, the checks are
    /// rewritten from the connected hosts: a disconnected host's row is
    /// dropped, and the answer names it.
    #[tokio::test]
    async fn a_group_export_drops_the_row_of_a_disconnected_host() {
        for argv in [&[][..], &["-t", "all"][..]] {
            let (mut session, buf, _dir, _server) = manual_export_fixture(&["h1", "h2"]).await;
            record_versions(&mut session, "h1");
            record_versions(&mut session, "h2");
            Export
                .call(&mut session, &matches(&Export, &[]))
                .await
                .unwrap();
            session.targets_mut().remove("h2").expect("h2 present");

            let first = buf.contents().len();
            Export
                .call(&mut session, &matches(&Export, argv))
                .await
                .unwrap();

            assert_eq!(check_rows(&session), ["h1 Some(Passed)"], "{argv:?}");
            let answer = buf.contents()[first..].to_owned();
            assert!(
                answer.lines().any(|l| l
                    == "testing.install.checks: dropped the rows of the hosts not connected: h2"),
                "{argv:?}: {answer}"
            );
            assert!(!answer.contains("kept the rows"), "{argv:?}: {answer}");
        }
    }

    /// A manual-workflow session on the document path: a document loaded, a
    /// report path whose `log` was never created, and `h1` with recorded
    /// versions. `dir` is the template dir.
    async fn document_manual_fixture() -> (Session, Buffer, tempfile::TempDir, MockServer) {
        let (mut session, buf, dir, server) = manual_export_fixture(&["h1"]).await;
        record_versions(&mut session, "h1");
        session.metadata_mut().base_mut().path =
            Some(dir.path().join("SUSE:Maintenance:1:1").join("log"));
        (session, buf, dir, server)
    }

    /// The export writes the install logs and creates no `log` file.
    #[tokio::test]
    async fn export_writes_install_logs_and_no_text_template() {
        let (mut session, buf, dir, _server) = document_manual_fixture().await;
        let rrid_dir = dir.path().join("SUSE:Maintenance:1:1");

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        let logs = rrid_dir.join(&session.config.install_logs);
        assert!(logs.join("h1.log").is_file(), "{:?}", buf.contents());
        assert!(!rrid_dir.join("log").exists());
        let out = buf.contents();
        assert!(out.contains("install logs written to"), "{out:?}");
        assert!(!out.contains("template exported to"), "{out:?}");
    }

    /// The export prints `commit`'s count line for the document as exported,
    /// and still succeeds while it owes errors. Mutations caught: no line, or
    /// counting the document before the export wrote it (4 errors, 0
    /// warnings).
    #[tokio::test]
    async fn export_prints_the_report_check_count_of_the_exported_document() {
        let (mut session, buf, _dir, _server) = document_manual_fixture().await;

        Export
            .call(&mut session, &matches(&Export, &[]))
            .await
            .unwrap();

        let out = buf.contents();
        let counts: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with("report_check: "))
            .collect();
        assert_eq!(counts, ["report_check: 5 errors, 1 warnings"], "{out}");
    }

    /// Mutation caught: a malformed `statistics` value of TeReGen's copy left
    /// out of the export's count.
    #[tokio::test]
    async fn export_counts_a_malformed_statistics_value() {
        let (mut session, buf, _dir, _server) = document_manual_fixture().await;
        let base = session.metadata_mut().base_mut();
        let mut raw = serde_json::to_value(base.document.as_ref().unwrap()).unwrap();
        raw["statistics"] = serde_json::json!({"time": {"wall": {"total": -1}}});
        base.adopt_unmodelled(&raw.to_string());

        Export
            .call(&mut session, &matches(&Export, &[]))
            .await
            .unwrap();

        let out = buf.contents();
        assert!(
            out.lines()
                .any(|l| l == "report_check: 5 errors, 2 warnings"),
            "{out}"
        );
    }

    /// A check that cannot run is reported as `commit` reports it, and the
    /// export still succeeds.
    #[tokio::test]
    async fn export_says_when_the_check_could_not_run_and_still_succeeds() {
        let (mut session, buf, _dir, _server) = manual_export_fixture(&["h1"]).await;
        record_versions(&mut session, "h1");
        session.metadata_mut().base_mut().path = None;

        Export
            .call(&mut session, &matches(&Export, &[]))
            .await
            .unwrap();

        let out = buf.contents();
        assert!(
            out.lines().any(|l| l
                == "report_check: could not run (cannot look for install logs: the report has \
                    no working directory)"),
            "{out}"
        );
    }

    /// The Auto workflow downloads the install log and creates no text
    /// template.
    #[tokio::test]
    async fn auto_downloads_install_logs_only() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let oqa = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/install.log"))
            .respond_with(ResponseTemplate::new(200).set_body_string("zypper install body\n"))
            .mount(&oqa)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let dir = tempfile::tempdir().unwrap();
        session.config.template_dir = dir.path().to_path_buf();
        let rrid_dir = dir.path().join("SUSE:Maintenance:1:1");
        let base = session.metadata_mut().base_mut();
        base.workflow = Workflow::Auto;
        base.document = Some(minimal_document());
        base.path = Some(rrid_dir.join("log"));
        session.metadata_mut().openqa_mut().auto =
            Some(seeded_auto(&format!("{}/install.log", oqa.uri())));
        seed_empty_overview(&mut session);

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        let logfile = rrid_dir
            .join(&session.config.install_logs)
            .join("sles_15-SP5_x86_64.log");
        assert!(logfile.is_file(), "{:?}", buf.contents());
        assert!(!rrid_dir.join("log").exists());
    }

    /// With nothing to download the export says so rather than naming a
    /// directory that holds nothing.
    #[tokio::test]
    async fn kernel_without_logs_reports_none_written() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let dir = tempfile::tempdir().unwrap();
        session.config.template_dir = dir.path().to_path_buf();
        let base = session.metadata_mut().base_mut();
        base.workflow = Workflow::Kernel;
        base.document = Some(minimal_document());
        base.path = Some(dir.path().join("SUSE:Maintenance:1:1").join("log"));
        seed_empty_overview(&mut session);

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("no install logs written"), "{out:?}");
        assert!(!dir.path().join("SUSE:Maintenance:1:1/log").exists());
    }

    /// Dashboard + openQA + QAM mocks that answer one incident build with a
    /// single openQA version, so an overview fetch yields rows.
    async fn overview_server() -> MockServer {
        use wiremock::matchers::{method, path_regex, query_param};
        use wiremock::{Mock, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/api/incident_settings/.*$"))
            .and(query_param("project", "SUSE:Maintenance:1"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"version": "15-SP5",
                 "settings": {"BUILD": "20260101-1", "DISTRI": "sle", "VERSION": "15-SP5"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "JobGroups": [], "jobs": []
            })))
            .mount(&server)
            .await;
        server
    }

    /// Points every datasource the overview fetch resolves from config at `server`.
    fn point_overview_config_at(session: &mut Session, server: &MockServer) {
        session.config.qem_dashboard_api = format!("{}/api", server.uri());
        session.config.openqa_instance = server.uri();
        session.config.reports_url = format!("{}/testreports", server.uri());
    }

    fn authored_extra(session: &Session) -> std::collections::BTreeMap<String, serde_json::Value> {
        session
            .metadata()
            .base()
            .document
            .as_ref()
            .and_then(|d| d.testing.openqa.as_ref())
            .map(|o| o.extra.clone())
            .unwrap_or_default()
    }

    /// Regression: `openqa_overview` followed by `export` (no `--export`) left the
    /// overview out of the document, because nothing saved the result.
    #[tokio::test]
    async fn overview_then_export_authors_testing_openqa_extra() {
        use crate::commands::OpenQAOverview;

        let server = overview_server().await;
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let dir = tempfile::tempdir().unwrap();
        session.config.template_dir = dir.path().to_path_buf();
        let base = session.metadata_mut().base_mut();
        base.workflow = Workflow::Auto;
        base.document = Some(minimal_document());

        let uri = server.uri();
        let args = matches(
            &OpenQAOverview,
            &[
                "--url-dashboard-qam",
                &uri,
                "--url-openqa",
                &uri,
                "--url-qam",
                &uri,
            ],
        );
        OpenQAOverview.call(&mut session, &args).await.unwrap();
        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        let extra = authored_extra(&session);
        assert!(extra.contains_key("single_incidents"), "{extra:?}");
    }

    /// With nothing saved, `export` fetches the overview itself.
    #[tokio::test]
    async fn export_fetches_overview_when_none_saved() {
        let server = overview_server().await;
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        point_overview_config_at(&mut session, &server);
        let dir = tempfile::tempdir().unwrap();
        session.config.template_dir = dir.path().to_path_buf();
        let base = session.metadata_mut().base_mut();
        base.workflow = Workflow::Auto;
        base.document = Some(minimal_document());
        assert!(session.metadata().openqa().overview.is_none());

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        assert!(authored_extra(&session).contains_key("single_incidents"));
        assert!(session.metadata().openqa().overview.is_some());
    }

    /// A saved overview is exported as-is: the overview endpoints see no request.
    #[tokio::test]
    async fn export_reuses_saved_overview() {
        use wiremock::matchers::method;
        use wiremock::{Mock, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        point_overview_config_at(&mut session, &server);
        let dir = tempfile::tempdir().unwrap();
        session.config.template_dir = dir.path().to_path_buf();
        let base = session.metadata_mut().base_mut();
        base.workflow = Workflow::Auto;
        base.document = Some(minimal_document());
        session.metadata_mut().openqa_mut().overview =
            Some(mtui_datasources::OpenQAOverviewResult {
                single_incidents: vec![mtui_datasources::VersionResult {
                    version: "15-SP9".to_owned(),
                    status: "passed".to_owned(),
                    ..Default::default()
                }],
                ..Default::default()
            });

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        let rows = authored_extra(&session)["single_incidents"].to_string();
        assert!(rows.contains("15-SP9"), "{rows}");
    }

    /// An unreachable dashboard costs the overview rows, never the export.
    #[tokio::test]
    async fn export_overview_fetch_failure_still_exports() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let failing = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&failing)
            .await;
        let oqa = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/install.log"))
            .respond_with(ResponseTemplate::new(200).set_body_string("zypper install body\n"))
            .mount(&oqa)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        point_overview_config_at(&mut session, &failing);
        let dir = tempfile::tempdir().unwrap();
        session.config.template_dir = dir.path().to_path_buf();
        let base = session.metadata_mut().base_mut();
        base.workflow = Workflow::Auto;
        base.document = Some(minimal_document());
        session.metadata_mut().openqa_mut().auto =
            Some(seeded_auto(&format!("{}/install.log", oqa.uri())));

        let args = matches(&Export, &[]);
        Export.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(
            out.contains("WARNING: openQA overview unavailable"),
            "{out}"
        );
        assert!(session.metadata().openqa().overview.is_none());
        let openqa = session
            .metadata()
            .base()
            .document
            .as_ref()
            .and_then(|d| d.testing.openqa.clone())
            .expect("testing.openqa authored");
        assert!(openqa.install.is_some());
        assert!(!openqa.extra.contains_key("single_incidents"));
    }

    /// With no document loaded nothing is authored: no panic, and `document`
    /// stays `None` rather than being conjured from nothing.
    #[tokio::test]
    async fn author_onto_document_is_a_noop_without_a_loaded_document() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        assert!(session.metadata().base().document.is_none());

        let touched = author_onto_document(&mut session, None, &[], None, None);

        assert!(session.metadata().base().document.is_none());
        assert!(touched.is_empty());
        assert!(!session.metadata().base().document_dirty);
    }

    /// Behind the command's own refusal, the authoring itself leaves a report
    /// with a pending saved copy alone.
    #[tokio::test]
    async fn author_onto_document_leaves_a_pending_report_untouched() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let base = session.metadata_mut().base_mut();
        base.document = Some(minimal_document());
        base.pending_uncommitted = Some(mtui_testreport::PendingEdits {
            path: "/nowhere/document.uncommitted.json".into(),
            saved: Err("unread".to_owned()),
        });
        let before = base.document.clone();
        let overview = mtui_datasources::OpenQAOverviewResult {
            single_incidents: vec![mtui_datasources::VersionResult {
                version: "15-SP6".to_owned(),
                status: "passed".to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let touched = author_onto_document(&mut session, None, &[], Some(&overview), None);

        assert!(touched.is_empty());
        assert_eq!(session.metadata().base().document, before);
    }

    #[test]
    fn document_line_is_none_when_nothing_was_touched() {
        assert_eq!(document_line(&[]), None);
    }

    #[test]
    fn document_line_joins_touched_pointers() {
        assert_eq!(
            document_line(&["testing.install", "people.testers"]),
            Some("document: testing.install, people.testers updated".to_owned())
        );
    }

    /// `people.testers`' identity is the oscrc principal, not a second
    /// config key.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    // `set_var`/`remove_var` are `unsafe` in edition 2024; `#[serial]` makes
    // the mutation of the process-global `$OSC_CONFIG` exclusive.
    #[allow(unsafe_code)]
    async fn build_tester_entry_uses_the_oscrc_principal() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let dir = tempfile::TempDir::new().unwrap();
        let key = dir.path().join("id_unused");
        std::fs::write(&key, "never read\n").unwrap();
        let oscrc = dir.path().join("oscrc");
        std::fs::write(
            &oscrc,
            format!(
                "[{}]\nuser = qamuser\nsshkey = {}\n",
                session.config.obs_api_url,
                key.display()
            ),
        )
        .unwrap();
        // SAFETY: inside the `#[serial(osc_config_env)]` critical section.
        unsafe { std::env::set_var("OSC_CONFIG", &oscrc) };
        let tester = build_tester_entry(&session);
        // SAFETY: still inside that critical section.
        unsafe { std::env::remove_var("OSC_CONFIG") };

        let tester = tester.expect("oscrc credentials resolved");
        assert_eq!(tester.name, "qamuser");
        assert_eq!(tester.mtui.as_deref(), Some(env!("CARGO_PKG_VERSION")));
        assert!(tester.at.is_none(), "server-stamped, never set by mtui");
    }

    /// A missing/unusable oscrc must not block the export: `None`, not
    /// an error.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    #[allow(unsafe_code)]
    async fn build_tester_entry_is_none_without_usable_credentials() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        // SAFETY: inside the `#[serial(osc_config_env)]` critical section.
        unsafe { std::env::set_var("OSC_CONFIG", "/nonexistent/oscrc-for-tests") };
        let tester = build_tester_entry(&session);
        // SAFETY: still inside that critical section.
        unsafe { std::env::remove_var("OSC_CONFIG") };

        assert!(tester.is_none());
    }

    /// `export` while a saved copy is pending.
    mod saved_edits {
        use crate::commands::saved_edits_testkit::*;

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_discard_after_a_refused_export_uploads_nothing_edited() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            edit_in_a_session_that_ends(tmp.path(), &server, None).await;
            let (mut session, _buf) = session_in(tmp.path(), &server);
            load(&mut session, &[]).await.unwrap();
            let before = document(&session);

            let args = matches(&crate::commands::Export, &[]);
            let err = crate::commands::Export
                .call(&mut session, &args)
                .await
                .unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("--restore-uncommitted")),
                "{err:?}"
            );
            assert_eq!(document(&session), before);

            load(&mut session, &["--discard-authored"]).await.unwrap();
            let (_store, store_file) = store_path();
            mount_auth_success(&server).await;
            let fixture: ReportDocument = document_json(RRID, "maintenance").parse().unwrap();
            Mock::given(method("PUT"))
                .and(path(format!("/reports/{RRID}")))
                .respond_with(
                    ResponseTemplate::new(202)
                        .set_body_string(serde_json::to_string(&fixture).unwrap())
                        .insert_header("etag", "\"fresh\""),
                )
                .mount(&server)
                .await;
            assert_eq!(session.document_dirty(RRID), Some(false));
            assert_eq!(document(&session), fixture);
            let client = teregen_v2_client(&server, store_file);
            crate::commands::commit::upload_and_report(&mut session, &client)
                .await
                .unwrap();
            let puts: Vec<serde_json::Value> = server
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .filter(|r| r.method.as_str() == "PUT")
                .map(|r| serde_json::from_slice(&r.body).unwrap())
                .collect();
            assert_eq!(puts.len(), 1);
            assert_eq!(puts[0], serde_json::to_value(&fixture).unwrap());
        }
    }

    #[tokio::test]
    async fn a_minimal_report_without_openqa_results_is_skipped_for_its_real_reason() {
        let (mut session, buf, _dir, _server) = manual_export_fixture(&[]).await;
        let minimal: mtui_types::report_document::ReportDocument =
            mtui_types::fixtures::slfo_minimal().parse().unwrap();
        session.metadata_mut().base_mut().document = Some(minimal.clone());

        Export
            .call(&mut session, &matches(&Export, &[]))
            .await
            .unwrap();

        assert_eq!(session.metadata().base().document, Some(minimal));
        assert!(!session.metadata().base().document_dirty);
        assert_eq!(
            buf.contents(),
            "skipped: SUSE:Maintenance:1:1 is a minimal report: no product composes this \
             update, so there is nothing to install, and there are no openQA results to export\n"
        );
    }
}
