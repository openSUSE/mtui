//! The `list_products` command.

use async_trait::async_trait;
use clap::ArgMatches;

use super::support::{add_hosts_arg, host_completion, select_hosts};
use crate::command::{Command, Scope};
use crate::error::CommandResult;
use crate::session::Session;

/// Prints the installed products on the reference hosts.
///
/// Renders each selected host's parsed [`System`](mtui_types::system::System)
/// through the display's `list_products` sink. Reflects whatever was last
/// parsed; `reload_products` refreshes it.
///
/// `-t/--target`-only, hence [`Scope::Active`]: it acts on the active template's
/// host set, not once per loaded template.
pub struct ListProducts;

#[async_trait]
impl Command for ListProducts {
    fn name(&self) -> &'static str {
        "list_products"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Prints the installed products on the reference hosts.")
    }

    fn scope(&self) -> Scope {
        Scope::Active
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_hosts_arg(cmd)
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        host_completion(session, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        // Snapshotted so the report borrow does not overlap the display's
        // mutable borrow.
        let hosts = select_hosts(session.targets(), args, true)?;
        let rows: Vec<(String, mtui_types::system::System)> = hosts
            .iter()
            .filter_map(|name| {
                session
                    .targets()
                    .get(name)
                    .map(|t| (name.clone(), t.system().clone()))
            })
            .collect();
        if rows.is_empty() {
            session.display.println("No hosts connected.");
            return Ok(());
        }
        for (name, system) in rows {
            session.display.list_products(&name, &system);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{empty_session, matches, session_with_hosts};
    use crate::error::CommandError;

    #[test]
    fn name_and_active_scope() {
        assert_eq!(ListProducts.name(), "list_products");
        // `-t`-only, so it stays active rather than fanning out per template.
        assert_eq!(ListProducts.scope(), Scope::Active);
    }

    #[tokio::test]
    async fn lists_host_with_products_label() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&ListProducts, &["-t", "h1"]);
        ListProducts.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("Reference host"), "{out}");
        assert!(out.contains("h1"), "{out}");
    }

    #[tokio::test]
    async fn no_hosts_prints_none_line() {
        let (mut session, buf) = empty_session();
        let args = matches(&ListProducts, &[]);
        ListProducts.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("No hosts connected."),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn unknown_host_errors() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&ListProducts, &["-t", "ghost"]);
        let err = ListProducts.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    #[tokio::test]
    async fn hostile_products_are_listed_as_one_bounded_line_each() {
        use crate::commands::testkit::{hostile_host, session_with_targets};
        use mtui_types::fixtures::hostile_field_shown;
        let (mut session, buf) =
            session_with_targets("SUSE:Maintenance:1:1", vec![hostile_host("h1", "")]);
        ListProducts
            .call(&mut session, &matches(&ListProducts, &["-t", "h1"]))
            .await
            .unwrap();
        let name = hostile_field_shown("SLES");
        assert_eq!(
            buf.contents(),
            format!(
                "Reference host: h1\n  Base product: {name}-15 5-x86_64\n  \
                 Installed Extensions and Modules:\n      Addon: {name} - version: 15 5\n\n"
            )
        );
    }
}
