//! Golden-vector tests for [`RequestReviewID`]. These lock the RRID parse
//! Contract: the exact set of strings that parse, and the exact error
//! category each malformed string produces.

use mtui_types::{RequestKind, RequestReviewID, RridParseError};

/// Every listed template parses. The `{m}` slot is the maintenance ID and
/// `{r}` the review ID; for SLFO the maintenance ID is the literal `1.1`
/// string, otherwise a plain integer.
#[test]
fn valid_rrids_parse() {
    // (template, maintenance_id token, review_id token)
    let cases = [
        ("SUSE:Maintenance:{m}:{r}", "7", "42"),
        ("S:M:{m}:{r}", "7", "42"),
        ("SUSE:M:{m}:{r}", "7", "42"),
        ("S:Maintenance:{m}:{r}", "7", "42"),
        ("S:S:{m}:{r}", "1.1", "42"),
        ("SUSE:S:{m}:{r}", "1.1", "42"),
        ("SUSE:SLFO:{m}:{r}", "1.1", "42"),
        ("S:SLFO:{m}:{r}", "1.1", "42"),
        ("S:K:{m}:{r}", "1.1", "42"),
        ("SUSE:K:{m}:{r}", "1.1", "42"),
        ("SUSE:SLFO_Kernel:{m}:{r}", "1.1", "42"),
        ("S:SLFO_Kernel:{m}:{r}", "1.1", "42"),
    ];

    for (template, mid, rid) in cases {
        let input = template.replace("{m}", mid).replace("{r}", rid);
        let rrid = RequestReviewID::parse(&input)
            .unwrap_or_else(|e| panic!("expected {input:?} to parse, got {e}"));

        // project always normalises to the canonical long form.
        assert_eq!(rrid.project, "SUSE", "project for {input:?}");
        assert_eq!(rrid.review_id, 42, "review_id for {input:?}");

        if rrid.kind.is_gitea_pull() {
            // SLFO keeps the maintenance_id as the "1.1" string.
            assert_eq!(
                rrid.maintenance_id, "1.1",
                "SLFO maintenance_id for {input:?}"
            );
        } else {
            assert_eq!(rrid.maintenance_id, "7", "maintenance_id for {input:?}");
        }
    }
}

/// An absent component is a MissingComponent. Four components are *required*,
/// not merely a maximum, so any shorter input fails on the first absent one —
/// the 3-token case locks that lower bound.
#[test]
fn missing_components_error() {
    for input in ["SUSE:Maintenance:1", "SUSE:Maintenance", "SUSE:M", "SUSE"] {
        let err = RequestReviewID::parse(input)
            .expect_err(&format!("expected {input:?} to fail with MissingComponent"));
        assert!(
            matches!(err, RridParseError::MissingComponent { .. }),
            "expected MissingComponent for {input:?}, got {err:?}"
        );
    }
}

/// A component that fails its parser is a ComponentParse error — unknown
/// project (`DOOH`, `openSUSE`), unknown kind (`boo`), a non-integer review ID
/// (`aa`), or a single bogus token whose first component isn't a valid
/// project (`d131dd02c5e6eec4`).
#[test]
fn component_parse_errors() {
    for input in [
        "SUSE:Maintenance:1:aa",
        "d131dd02c5e6eec4",
        "DOOH:Maintenance:1:2",
        "openSUSE:boo:1:2",
    ] {
        let err = RequestReviewID::parse(input)
            .expect_err(&format!("expected {input:?} to fail with ComponentParse"));
        assert!(
            matches!(err, RridParseError::ComponentParse { .. }),
            "expected ComponentParse for {input:?}, got {err:?}"
        );
    }
}

/// The kernel kind parses from its long form and its `K` alias, and renders
/// in the long form, distinct from the SLFO RRID with the same numbers.
#[test]
fn slfo_kernel_kind_parses_and_renders_long() {
    for input in ["S:K:1.0:420", "SUSE:SLFO_Kernel:1.0:420"] {
        let rrid = RequestReviewID::parse(input).unwrap();
        assert_eq!(rrid.kind, RequestKind::SlfoKernel, "{input}");
        assert_eq!(rrid.maintenance_id, "1.0");
        assert_eq!(rrid.review_id, 420);
        assert_eq!(rrid.to_string(), "SUSE:SLFO_Kernel:1.0:420");
    }
    assert_ne!(
        RequestReviewID::parse("S:K:1.0:420").unwrap(),
        RequestReviewID::parse("SUSE:SLFO:1.0:420").unwrap()
    );
}

/// An unknown kind names every accepted kind token; the kernel kind is
/// case- and spelling-sensitive.
#[test]
fn unknown_kind_lists_every_kind() {
    for (input, got) in [
        ("SUSE:slfo_kernel:1.0:420", "slfo_kernel"),
        ("SUSE:SLFO-Kernel:1.0:420", "SLFO-Kernel"),
    ] {
        let err = RequestReviewID::parse(input).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "OBS Request Review ID: Failed to parse 2. component. Expected one of SLFO, \
                 S, SLFO_Kernel, K, Maintenance, M, PI, P. Got: {got:?}"
            )
        );
    }
}

/// More than four components is TooMany.
#[test]
fn too_many_components_error() {
    let err = RequestReviewID::parse("SUSE:Maintenance:1:2:3")
        .expect_err("expected too-many-components failure");
    assert!(
        matches!(err, RridParseError::TooManyComponents { limit: 4 }),
        "got {err:?}"
    );
}

/// The canonical string round-trips.
#[test]
fn display_round_trips() {
    let rrid = "SUSE:Maintenance:1:2";
    assert_eq!(rrid, RequestReviewID::parse(rrid).unwrap().to_string());
}

/// Equality is by canonical string identity, so the short and long forms
/// compare equal, and differing review IDs compare unequal.
#[test]
fn equality_is_by_canonical_identity() {
    let long = RequestReviewID::parse("SUSE:Maintenance:1:1").unwrap();
    let short = RequestReviewID::parse("S:M:1:1").unwrap();
    let other = RequestReviewID::parse("SUSE:Maintenance:1:2").unwrap();

    assert_eq!(long, short);
    assert_ne!(long, other);
}

/// Hashing agrees with equality (`S:M:1:1` and `SUSE:Maintenance:1:1`
/// collide).
#[test]
fn equal_rrids_hash_equally() {
    use std::collections::HashSet;

    let mut set = HashSet::new();
    set.insert(RequestReviewID::parse("SUSE:Maintenance:1:1").unwrap());
    assert!(!set.insert(RequestReviewID::parse("S:M:1:1").unwrap()));
    assert_eq!(set.len(), 1);
}
