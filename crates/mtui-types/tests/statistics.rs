//! The typed `statistics` section against the committed schema.

use std::collections::BTreeMap;

use mtui_types::report_document::statistics::{
    Attribution, CAP, Dropped, DroppedKind, Model, Name, Seconds, Section, Statistics, Time,
    TimeRound, Timeline, Timestamp, TokenCounts, TokenRound, Tokens, ToolUse, Wall, is_valid_host,
};
use serde_json::{Value, json};

use crate::schema_conformance::{ConformanceError, validate_against_schema};

const MAXIMAL: &str = include_str!("fixtures/document/maximal.json");

/// Validates `statistics` as the section of an otherwise valid document.
fn validate(statistics: &Statistics) -> Result<(), Vec<ConformanceError>> {
    let mut document: Value = serde_json::from_str(MAXIMAL).unwrap();
    document["statistics"] = serde_json::to_value(statistics).unwrap();
    validate_against_schema(&document)
}

fn name(s: &str) -> Name {
    Name(s.to_owned())
}

fn at(s: &str) -> Option<Timestamp> {
    Some(Timestamp(s.to_owned()))
}

fn secs(s: f64) -> Option<Seconds> {
    Some(Seconds(s))
}

fn counts() -> TokenCounts {
    TokenCounts {
        input: Some(1),
        output: Some(2),
        reasoning: Some(3),
        cache_read: Some(4),
        cache_write: Some(5),
    }
}

fn seconds_by(names: &[&str]) -> BTreeMap<Name, Seconds> {
    names.iter().map(|n| (name(n), Seconds(1.5))).collect()
}

fn full() -> Statistics {
    Statistics {
        time: Some(Time {
            timeline: Some(Timeline {
                picked_at: at("2026-12-14T08:00:00Z"),
                validation_started_at: at("2026-12-14T08:05:00Z"),
                validation_finished_at: at("2026-12-14T09:00:00.25Z"),
                ready_at: at("2026-12-14T10:00:00+01:00"),
                decided_at: at("2026-12-14T11:00:00Z"),
            }),
            wall: Some(Wall {
                total: secs(10800.0),
                active: secs(7200.5),
                waiting: secs(3599.5),
            }),
            by_phase: Some(seconds_by(&["validate", "bug-draft", "orchestration"])),
            by_activity: Some(seconds_by(&["bug_testing", "other"])),
            rounds: Some(vec![TimeRound {
                kind: name("refute"),
                n: 1,
                started_at: at("2026-12-14T09:10:00Z"),
                seconds: secs(600.0),
            }]),
            waits: Some(seconds_by(&["session_busy", "host_locked"])),
            host_time: Some(BTreeMap::from([(
                "host-s390x.example.com".to_owned(),
                seconds_by(&["install", "reboot"]),
            )])),
        }),
        tokens: Some(Tokens {
            model: Some(Model::Many(vec!["model-a".into(), "model-b".into()])),
            harness: Some("opencode 2.4.4".into()),
            attribution: Some(Attribution::Inferred),
            by_phase: Some(BTreeMap::from([(name("bug-refute"), counts())])),
            by_activity: Some(BTreeMap::from([(name("report_writing"), counts())])),
            rounds: Some(vec![TokenRound {
                kind: name("remediate"),
                n: 2,
                counts: counts(),
            }]),
            by_tool: Some(vec![ToolUse {
                tool: "mtui_update".into(),
                calls: Some(3),
                result_bytes: Some(4096),
                est_tokens: Some(1024),
            }]),
        }),
    }
}

#[test]
fn full_statistics_validates_against_schema() {
    let full = full();
    assert_eq!(validate(&full), Ok(()));
    let back: Statistics = serde_json::from_value(serde_json::to_value(&full).unwrap()).unwrap();
    assert_eq!(back, full);
    assert_eq!(full.clone().fit(), (full.clone(), Vec::new()));
    // Every field above is set, so a key `read` set aside is one its list lacks.
    let wire = serde_json::to_value(&full).unwrap();
    assert_eq!(Statistics::read(wire), (full, Vec::new()));
}

/// Inputs that break every cap and rule, each beside a part that must survive.
fn ill_formed() -> Vec<Statistics> {
    let long = "x".repeat(CAP + 1);
    let many_names = |prefix: &str| -> BTreeMap<Name, Seconds> {
        (0..CAP + 10)
            .map(|i| (name(&format!("{prefix}{i:03}")), Seconds(1.0)))
            .collect()
    };
    let mut by_phase = many_names("p");
    by_phase.extend([
        (name("bug-draft"), Seconds(1.5)),
        (name("Bad"), Seconds(1.0)),
        (name("1st"), Seconds(1.0)),
        (name(""), Seconds(1.0)),
        (name("a b"), Seconds(1.0)),
        (Name(format!("a{long}")), Seconds(1.0)),
        (name("nan"), Seconds(f64::NAN)),
        (name("negative"), Seconds(-1.0)),
        (name("infinite"), Seconds(f64::INFINITY)),
    ]);
    let mut host_time: BTreeMap<String, BTreeMap<Name, Seconds>> = (0..CAP + 10)
        .map(|i| (format!("host{i:03}"), many_names("op")))
        .collect();
    for bad in ["host/1", "a b", "", long.as_str()] {
        host_time.insert(bad.to_owned(), seconds_by(&["install"]));
    }
    let mut rounds: Vec<TimeRound> = (1..=CAP as u64 + 10)
        .map(|n| TimeRound {
            kind: name("refute"),
            n,
            started_at: at(if n == 2 {
                "2026-12-14T08:00:60Z"
            } else {
                "2026-12-14 08:00:00Z"
            }),
            seconds: secs(-0.5),
        })
        .collect();
    rounds.insert(
        0,
        TimeRound {
            kind: name("refute"),
            n: 0,
            started_at: None,
            seconds: None,
        },
    );
    rounds.insert(
        0,
        TimeRound {
            kind: name("Refute"),
            n: 1,
            started_at: None,
            seconds: None,
        },
    );
    let time = Time {
        timeline: Some(Timeline {
            picked_at: at("2026-12-14 08:00:00Z"),
            validation_started_at: at("yesterday"),
            validation_finished_at: at("2026-12-14T08:00:00"),
            ready_at: at("2026-13-14T08:00:00Z"),
            decided_at: at("2026-12-14T08:00:00.5+01:00"),
        }),
        wall: Some(Wall {
            total: secs(f64::NAN),
            active: secs(-1.0),
            waiting: secs(0.5),
        }),
        by_phase: Some(by_phase),
        by_activity: Some(many_names("a")),
        rounds: Some(rounds),
        waits: Some(seconds_by(&["session_busy", "Host_Locked"])),
        host_time: Some(host_time),
    };
    let tokens = |model| Tokens {
        model: Some(model),
        harness: Some(long.clone()),
        attribution: Some(Attribution::Exact),
        by_phase: Some(
            (0..CAP + 10)
                .map(|i| (name(&format!("p{i:03}")), counts()))
                .chain([(name("Bad"), counts())])
                .collect(),
        ),
        by_activity: None,
        rounds: Some(
            (0..CAP as u64 + 10)
                .map(|n| TokenRound {
                    kind: name("remediate"),
                    n,
                    counts: counts(),
                })
                .collect(),
        ),
        by_tool: Some(
            (0..CAP + 10)
                .map(|i| ToolUse {
                    tool: if i == 3 {
                        long.clone()
                    } else {
                        format!("t{i}")
                    },
                    calls: Some(1),
                    result_bytes: None,
                    est_tokens: None,
                })
                .collect(),
        ),
    };
    let mut many: Vec<String> = (0..CAP + 10).map(|i| format!("m{i}")).collect();
    many[1].clone_from(&long);
    vec![
        Statistics {
            time: Some(time),
            tokens: Some(tokens(Model::Many(many))),
        },
        Statistics {
            time: None,
            tokens: Some(tokens(Model::Many(Vec::new()))),
        },
        Statistics {
            time: None,
            tokens: Some(tokens(Model::Many(vec![long.clone()]))),
        },
        Statistics {
            time: None,
            tokens: Some(tokens(Model::One(long.clone()))),
        },
    ]
}

#[test]
fn fit_output_always_validates() {
    for (i, input) in ill_formed().into_iter().enumerate() {
        assert!(validate(&input).is_err(), "input {i} must be ill-formed");
        let (fitted, dropped) = input.fit();
        assert_eq!(validate(&fitted), Ok(()), "input {i}");
        assert!(!dropped.is_empty(), "input {i}");
        let (refit, again) = fitted.clone().fit();
        assert_eq!((refit, again), (fitted, Vec::new()), "input {i}");
    }

    let (fitted, dropped) = ill_formed().remove(0).fit();
    let pointers: Vec<&str> = dropped.iter().map(|d| d.pointer.as_str()).collect();
    let time = fitted.time.unwrap();
    let by_phase = time.by_phase.unwrap();
    assert_eq!(by_phase.len(), CAP);
    assert_eq!(by_phase.get(&name("bug-draft")), Some(&Seconds(1.5)));
    for pointer in [
        "/statistics/time/by_phase/Bad",
        "/statistics/time/by_phase/1st",
        "/statistics/time/by_phase/a b",
        "/statistics/time/by_phase/nan",
        "/statistics/time/by_phase/negative",
        "/statistics/time/by_phase/infinite",
        "/statistics/time/host_time/host~11",
        "/statistics/time/rounds/0",
        "/statistics/time/rounds/1",
        "/statistics/time/rounds/2/started_at",
        "/statistics/time/rounds/2/seconds",
        "/statistics/time/rounds/3/started_at",
        "/statistics/time/timeline/picked_at",
        "/statistics/time/timeline/validation_started_at",
        "/statistics/time/timeline/validation_finished_at",
        "/statistics/time/timeline/ready_at",
        "/statistics/time/wall/total",
        "/statistics/time/wall/active",
        "/statistics/time/waits/Host_Locked",
        "/statistics/tokens/harness",
        "/statistics/tokens/model/1",
        "/statistics/tokens/by_tool/3",
    ] {
        assert!(pointers.contains(&pointer), "{pointer} in {pointers:?}");
    }
    let timeline = time.timeline.unwrap();
    assert_eq!(timeline.decided_at, at("2026-12-14T08:00:00.5+01:00"));
    assert_eq!(time.wall.unwrap().waiting, secs(0.5));
    assert_eq!(time.rounds.unwrap().len(), CAP);
    let tokens = fitted.tokens.unwrap();
    assert_eq!(tokens.harness, None, "an over-long string goes whole");
    let Some(Model::Many(models)) = tokens.model else {
        panic!("the model list keeps its short names");
    };
    assert_eq!(models.len(), CAP);
    assert!(models.iter().all(|m| m.len() < CAP));
    assert_eq!(tokens.by_tool.unwrap()[3].tool, "t4");
}

#[test]
fn fit_drops_a_model_left_with_no_names() {
    for input in ill_formed().into_iter().skip(1) {
        let (fitted, dropped) = input.fit();
        assert_eq!(fitted.tokens.unwrap().model, None);
        assert!(
            dropped
                .iter()
                .any(|d| d.pointer == "/statistics/tokens/model"),
            "{dropped:?}"
        );
    }
}

#[test]
fn absent_parts_serialize_to_nothing() {
    let cases = [
        (Statistics::default(), json!({})),
        (
            Statistics {
                time: Some(Time::default()),
                tokens: Some(Tokens::default()),
            },
            json!({"time": {}, "tokens": {}}),
        ),
        (
            Statistics {
                time: Some(Time {
                    timeline: Some(Timeline::default()),
                    wall: Some(Wall::default()),
                    rounds: Some(vec![TimeRound {
                        kind: name("refute"),
                        n: 1,
                        started_at: None,
                        seconds: None,
                    }]),
                    ..Time::default()
                }),
                tokens: Some(Tokens {
                    rounds: Some(vec![TokenRound {
                        kind: name("refute"),
                        n: 1,
                        counts: TokenCounts::default(),
                    }]),
                    by_tool: Some(vec![ToolUse {
                        tool: "t".into(),
                        calls: None,
                        result_bytes: None,
                        est_tokens: None,
                    }]),
                    ..Tokens::default()
                }),
            },
            json!({
                "time": {"timeline": {}, "wall": {}, "rounds": [{"kind": "refute", "n": 1}]},
                "tokens": {
                    "rounds": [{"kind": "refute", "n": 1, "counts": {}}],
                    "by_tool": [{"tool": "t"}]
                }
            }),
        ),
    ];
    for (statistics, expected) in cases {
        assert_eq!(serde_json::to_value(&statistics).unwrap(), expected);
        assert_eq!(validate(&statistics), Ok(()));
    }
}

#[test]
fn model_accepts_string_or_list() {
    for (raw, model) in [
        (json!("model-a"), Model::One("model-a".into())),
        (
            json!(["model-a", "model-b"]),
            Model::Many(vec!["model-a".into(), "model-b".into()]),
        ),
    ] {
        let wire = json!({"tokens": {"model": raw}});
        let statistics: Statistics = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(statistics.tokens.as_ref().unwrap().model, Some(model));
        assert_eq!(serde_json::to_value(&statistics).unwrap(), wire);
        assert_eq!(validate(&statistics), Ok(()));
    }
    assert!(serde_json::from_value::<Statistics>(json!({"tokens": {"model": 1}})).is_err());
}

#[test]
fn unknown_keys_are_refused() {
    for wire in [
        json!({"extra": 1}),
        json!({"time": {"waits": {"session_busy": 1}, "extra": 1}}),
        json!({"tokens": {"by_tool": [{"tool": "t", "estimated_tokens": 1}]}}),
    ] {
        assert!(
            serde_json::from_value::<Statistics>(wire.clone()).is_err(),
            "{wire}"
        );
    }
}

/// Each value sits on a boundary, so the schema and the typed check must agree.
#[test]
fn boundaries_match_the_schema() {
    let at_cap = "x".repeat(CAP);
    let multibyte = "\u{e9}".repeat(CAP);
    let accepted = Statistics {
        time: Some(Time {
            wall: Some(Wall {
                total: secs(0.0),
                ..Wall::default()
            }),
            by_phase: Some(BTreeMap::from([(
                Name(format!("a{}", "b".repeat(CAP - 1))),
                Seconds(0.0),
            )])),
            host_time: Some(BTreeMap::from([(at_cap.clone(), seconds_by(&["install"]))])),
            ..Time::default()
        }),
        tokens: Some(Tokens {
            harness: Some(at_cap.clone()),
            model: Some(Model::One(multibyte.clone())),
            ..Tokens::default()
        }),
    };
    assert_eq!(validate(&accepted), Ok(()));
    assert_eq!(accepted.clone().fit(), (accepted, Vec::new()));

    let past = Statistics {
        tokens: Some(Tokens {
            model: Some(Model::One(format!("{multibyte}x"))),
            ..Tokens::default()
        }),
        ..Statistics::default()
    };
    assert!(validate(&past).is_err());
    assert_eq!(past.fit().0, Statistics::default());

    assert!(Seconds(0.0).is_valid());
    assert!(name(&"a".repeat(CAP)).is_valid());
    assert!(!name(&"a".repeat(CAP + 1)).is_valid());
    assert!(is_valid_host(&at_cap));
    assert!(!is_valid_host(&format!("{at_cap}x")));
    for bad in ["aB", "a-B", "a_b_C"] {
        assert!(!name(bad).is_valid(), "{bad}");
        let statistics = Statistics {
            time: Some(Time {
                waits: Some(seconds_by(&[bad])),
                ..Time::default()
            }),
            ..Statistics::default()
        };
        assert!(validate(&statistics).is_err(), "{bad}");
    }
}

/// A second of 60 is a leap second, which the format allows only at 23:59 UTC.
#[test]
fn leap_seconds_match_the_schema() {
    for (timestamp, valid) in [
        ("2026-12-14T08:00:60Z", false),
        ("2026-12-31T23:59:60Z", true),
        ("2026-12-31T23:59:60.5Z", true),
        ("2027-01-01T00:59:60+01:00", true),
        ("2026-12-31T22:59:60-01:00", true),
        ("2026-12-31T23:59:60+01:00", false),
    ] {
        assert_eq!(
            Timestamp(timestamp.to_owned()).is_valid(),
            valid,
            "{timestamp}"
        );
        let statistics = Statistics {
            time: Some(Time {
                timeline: Some(Timeline {
                    picked_at: at(timestamp),
                    ..Timeline::default()
                }),
                ..Time::default()
            }),
            ..Statistics::default()
        };
        assert_eq!(validate(&statistics).is_ok(), valid, "{timestamp}");
    }
}

/// Mutations caught: `under` winning (`wall.total`), `self` replacing
/// `under` wholesale (`wall.active`, `by_phase.refute`, `harness`), and lists
/// merged entry by entry (`by_tool`).
#[test]
fn over_keeps_the_local_value_per_part_and_every_server_only_part() {
    let local = Statistics {
        time: Some(Time {
            wall: Some(Wall {
                total: secs(5.0),
                ..Wall::default()
            }),
            by_phase: Some(BTreeMap::from([(name("validate"), Seconds(1.0))])),
            ..Time::default()
        }),
        tokens: Some(Tokens {
            by_tool: Some(vec![ToolUse {
                tool: "a".into(),
                calls: Some(1),
                result_bytes: None,
                est_tokens: None,
            }]),
            ..Tokens::default()
        }),
    };
    let server = Statistics {
        time: Some(Time {
            wall: Some(Wall {
                total: secs(9.0),
                active: secs(3.0),
                waiting: None,
            }),
            by_phase: Some(BTreeMap::from([
                (name("validate"), Seconds(7.0)),
                (name("refute"), Seconds(2.0)),
            ])),
            ..Time::default()
        }),
        tokens: Some(Tokens {
            harness: Some("h".into()),
            by_tool: Some(vec![ToolUse {
                tool: "b".into(),
                calls: Some(2),
                result_bytes: None,
                est_tokens: None,
            }]),
            ..Tokens::default()
        }),
    };

    let merged = local.clone().over(server);

    let time = merged.time.unwrap();
    assert_eq!(
        time.wall,
        Some(Wall {
            total: secs(5.0),
            active: secs(3.0),
            waiting: None,
        })
    );
    assert_eq!(
        time.by_phase,
        Some(BTreeMap::from([
            (name("refute"), Seconds(2.0)),
            (name("validate"), Seconds(1.0)),
        ]))
    );
    let tokens = merged.tokens.unwrap();
    assert_eq!(tokens.harness.as_deref(), Some("h"));
    assert_eq!(tokens.by_tool, local.tokens.unwrap().by_tool);
}

/// A body `serde_json::Value` cannot hold still yields its section.
/// Mutation caught: reading the section through a whole-body `Value`.
#[test]
fn of_document_reads_the_section_of_a_body_that_cannot_be_read_whole() {
    let mut document: Value = serde_json::from_str(MAXIMAL).unwrap();
    document["statistics"] = serde_json::to_value(full()).unwrap();
    let body = document.to_string();
    let raw = format!("{}, \"zz\": 1e400}}", body.strip_suffix('}').unwrap());
    assert!(serde_json::from_str::<Value>(&raw).is_err());

    assert_eq!(
        Statistics::of_document(&raw).unwrap(),
        Some((full(), Vec::new()))
    );
}

/// Mutations caught: a malformed section read as absent, and one unreadable
/// part losing the parts beside it.
#[test]
fn of_document_keeps_the_parts_it_can_read() {
    assert_eq!(Statistics::of_document(MAXIMAL).unwrap(), None);
    let mut document: Value = serde_json::from_str(MAXIMAL).unwrap();
    document["statistics"] = json!({
        "time": {"wall": {"total": 2}, "waits": {"x": "long"}},
        "tokens": {"zz": 1, "harness": "h"},
        "zz": {},
    });

    let (read, dropped) = Statistics::of_document(&document.to_string())
        .unwrap()
        .unwrap();

    assert_eq!(
        read,
        Statistics {
            time: Some(Time {
                wall: Some(Wall {
                    total: secs(2.0),
                    ..Wall::default()
                }),
                ..Time::default()
            }),
            tokens: Some(Tokens {
                harness: Some("h".into()),
                ..Tokens::default()
            }),
        }
    );
    assert_eq!(
        kinds(&dropped),
        [
            ("/statistics/tokens/zz", DroppedKind::Unmodelled),
            ("/statistics/zz", DroppedKind::Unmodelled),
            ("/statistics/time/waits", DroppedKind::Refused),
        ]
    );
}

fn kinds(dropped: &[Dropped]) -> Vec<(&str, DroppedKind)> {
    dropped
        .iter()
        .map(|d| (d.pointer.as_str(), d.kind))
        .collect()
}

/// A key the model lacks is set aside alone, at its own pointer, whatever
/// its depth and whatever it holds. Mutations caught: the keys not set aside
/// before the typed read (the parts beside each are lost), one named as
/// refused, a list's or a map's members not walked, an object left with no
/// key read as a part (`timeline`), and a round losing the `counts` it
/// requires to one.
#[test]
fn read_sets_an_unmodelled_key_aside_and_reads_the_keys_beside_it() {
    let (read, dropped) = Statistics::read(json!({
        "future": null,
        "time": {
            "paused": {"a": null},
            "wall": {"total": 2, "paused": 3},
            "timeline": {"reopened_at": "x"},
            "rounds": [{"kind": "refute", "n": 1, "note": "x"}],
            "host_time": {"h1": {"install": 4}},
        },
        "tokens": {
            "harness": "h",
            "by_phase": {"validate": {"input": 1, "billed": 2}},
            "rounds": [
                {"kind": "refute", "n": 1, "counts": {"output": 5, "billed": 2}},
                {"kind": "refute", "n": 2, "counts": {"billed": 2}},
            ],
        },
    }));

    let expected: Statistics = serde_json::from_value(json!({
        "time": {
            "wall": {"total": 2},
            "rounds": [{"kind": "refute", "n": 1}],
            "host_time": {"h1": {"install": 4}},
        },
        "tokens": {
            "harness": "h",
            "by_phase": {"validate": {"input": 1}},
            "rounds": [
                {"kind": "refute", "n": 1, "counts": {"output": 5}},
                {"kind": "refute", "n": 2, "counts": {}},
            ],
        },
    }))
    .unwrap();
    assert_eq!(read, expected);
    assert_eq!(
        kinds(&dropped),
        [
            ("/statistics/future", DroppedKind::Unmodelled),
            ("/statistics/time/paused", DroppedKind::Unmodelled),
            ("/statistics/time/rounds/0/note", DroppedKind::Unmodelled),
            (
                "/statistics/time/timeline/reopened_at",
                DroppedKind::Unmodelled
            ),
            ("/statistics/time/wall/paused", DroppedKind::Unmodelled),
            (
                "/statistics/tokens/by_phase/validate/billed",
                DroppedKind::Unmodelled
            ),
            (
                "/statistics/tokens/rounds/0/counts/billed",
                DroppedKind::Unmodelled
            ),
            (
                "/statistics/tokens/rounds/1/counts/billed",
                DroppedKind::Unmodelled
            ),
        ]
    );
}

/// Mutation caught: a refused value beside a key the model lacks named as
/// unmodelled, or not named.
#[test]
fn read_refuses_a_malformed_value_beside_an_unmodelled_key() {
    let (read, dropped) = Statistics::read(json!({
        "time": {"wall": {"total": -1, "active": 4, "paused": 3}},
    }));

    assert_eq!(
        read.time.and_then(|t| t.wall),
        Some(Wall {
            active: secs(4.0),
            ..Wall::default()
        })
    );
    assert_eq!(
        kinds(&dropped),
        [
            ("/statistics/time/wall/paused", DroppedKind::Unmodelled),
            ("/statistics/time/wall/total", DroppedKind::Refused),
        ]
    );
}

/// The schema's `integer` accepts a whole number written as a float, which
/// no `u64` reads, and its `string` a C0 control, so `read` names more than
/// the schema refuses. Mutations caught: such a list read, not named, or
/// named as an unmodelled key, and a `harness` holding ESC kept or not named.
#[test]
fn read_names_values_the_schema_accepts() {
    let section = json!({
        "time": {"rounds": [{"kind": "refute", "n": 2.0}]},
        "tokens": {
            "harness": "a\u{1b}b",
            "rounds": [{"kind": "refute", "n": 1e3, "counts": {}}],
            "by_tool": [{"tool": "x", "calls": 1e30}],
        },
    });
    let mut document: Value = serde_json::from_str(MAXIMAL).unwrap();
    document["statistics"] = section.clone();
    assert_eq!(validate_against_schema(&document), Ok(()));

    let (read, dropped) = Statistics::read(section);

    assert_eq!(read, Statistics::default());
    let unreadable = |pointer: &str| Dropped {
        pointer: pointer.to_owned(),
        kind: DroppedKind::Refused,
        reason: "not a value this model reads".to_owned(),
    };
    assert_eq!(
        dropped,
        [
            unreadable("/statistics/time/rounds"),
            unreadable("/statistics/tokens/by_tool"),
            unreadable("/statistics/tokens/rounds"),
            Dropped {
                pointer: "/statistics/tokens/harness".to_owned(),
                kind: DroppedKind::Refused,
                reason: TEXT_REFUSAL.to_owned(),
            },
        ]
    );
}

/// Each free text is refused for DEL, the C1 block, a character of each range
/// `is_invisible_format` names and either separator, and kept with tab,
/// newline, carriage return and the visible characters next to the refused
/// ranges. Mutations caught: only C0 controls, DEL and U+009B refused, only
/// U+200B and U+202E of the format characters refused, either separator let
/// through, and tab, newline or carriage return refused.
#[test]
fn read_drops_text_holding_a_control_or_an_invisible_format_character() {
    let tokens = |text: &str| {
        Statistics::read(json!({"tokens": {
            "harness": text,
            "model": [text],
            "by_tool": [{"tool": text}],
        }}))
    };
    let refused = |pointer: &str| Dropped {
        pointer: pointer.to_owned(),
        kind: DroppedKind::Refused,
        reason: TEXT_REFUSAL.to_owned(),
    };
    let all_dropped = [
        refused("/statistics/tokens/model/0"),
        Dropped {
            reason: "an empty model list".to_owned(),
            ..refused("/statistics/tokens/model")
        },
        refused("/statistics/tokens/harness"),
        refused("/statistics/tokens/by_tool/0"),
    ];
    let bad = [
        // DEL, then the ends and middle of C1 (U+0085 is NEL).
        '\u{7f}',
        '\u{80}',
        '\u{85}',
        '\u{90}',
        '\u{9b}',
        '\u{9d}',
        '\u{9f}',
        // Each range of `is_invisible_format`, both ends and inside the wide ones.
        '\u{ad}',
        '\u{61c}',
        '\u{180e}',
        '\u{200b}',
        '\u{200d}',
        '\u{200f}',
        '\u{202a}',
        '\u{202e}',
        '\u{2060}',
        '\u{2066}',
        '\u{2067}',
        '\u{2069}',
        '\u{206f}',
        '\u{feff}',
        '\u{fff9}',
        '\u{fffb}',
        '\u{13430}',
        '\u{1343f}',
        '\u{1bca0}',
        '\u{1bca3}',
        '\u{1d173}',
        '\u{1d17a}',
        '\u{e0000}',
        '\u{e0001}',
        '\u{e0020}',
        '\u{e007f}',
        '\u{2028}',
        '\u{2029}',
    ];
    let kept: Vec<String> = bad
        .into_iter()
        .filter(|bad| {
            let (read, dropped) = tokens(&format!("a{bad}b"));
            read != Statistics::default() || dropped != all_dropped
        })
        .map(|bad| format!("U+{:04X}", u32::from(bad)))
        .collect();
    assert_eq!(kept, [""; 0], "not refused in all three texts");
    for kept in ["a\tb\nc\rd", "~\u{a0}\u{2027}\u{202f}é"] {
        let (read, dropped) = tokens(kept);
        assert_eq!(
            serde_json::to_value(&read).unwrap(),
            json!({"tokens": {
                "harness": kept,
                "model": [kept],
                "by_tool": [{"tool": kept}],
            }})
        );
        assert_eq!(dropped, []);
    }
}

/// An upload writes into the section as it came, so a key the model lacks
/// goes back at every depth, beside a value written next to it and inside a
/// list left alone. Mutations caught: an object holding a changed value
/// replaced whole (`wall.paused`), and the section rebuilt from the reading.
#[test]
fn onto_sends_back_each_unmodelled_key_as_it_came() {
    let section = json!({
        "future": {"a": null},
        "time": {
            "paused": 1,
            "wall": {"total": 2, "active": 4, "paused": 3},
            "rounds": [{"kind": "refute", "n": 1, "note": "x"}],
        },
    });
    let raw = serde_json::value::to_raw_value(&section).unwrap();
    let (server, _) = Statistics::read(section.clone());
    let local: Statistics =
        serde_json::from_value(json!({"time": {"wall": {"total": 5}}})).unwrap();

    let (sent, written) = local.over(server.clone()).onto(&server, Some(&raw));

    let Section::Json(sent) = sent else {
        panic!("the section is sent");
    };
    let mut expected = section;
    expected["time"]["wall"]["total"] = json!(5.0);
    assert!(written);
    assert_eq!(serde_json::from_str::<Value>(sent.get()).unwrap(), expected);
}

/// A null is no value: it is named, and a part holding only nulls is not
/// read. Mutations caught: nulls passed to the typed read, which does not
/// name `wall`, and the object of a null kept, which names `harness` itself.
#[test]
fn read_names_each_null_and_keeps_no_part_of_nulls_alone() {
    let (read, dropped) = Statistics::read(json!({
        "time": {"wall": null, "waits": {"a": null}},
        "tokens": {"harness": {"x": null}},
    }));

    assert_eq!(read, Statistics::default());
    let pointers: Vec<&str> = dropped.iter().map(|d| d.pointer.as_str()).collect();
    assert_eq!(
        pointers,
        [
            "/statistics/time/waits/a",
            "/statistics/time/wall",
            "/statistics/tokens/harness/x",
        ]
    );
}

/// What `read` makes of `section`, as JSON, and the pointers it names.
fn read_json(section: &Value) -> (Value, Vec<String>) {
    let (read, dropped) = Statistics::read(section.clone());
    (
        serde_json::to_value(&read).unwrap(),
        dropped.into_iter().map(|d| d.pointer).collect(),
    )
}

/// A value that is no object where one belongs is named alone and what stands
/// beside it is read; serde would fill a struct from a list by position. A
/// round keeps the `counts` it requires, empty. Mutations caught: the check
/// left out, made for lists alone, for structs alone or for maps alone, a key
/// not escaped, and a refused `counts` removed, which loses every round.
#[test]
fn read_names_each_value_that_is_no_object_where_one_belongs() {
    let round = json!({"kind": "refute", "n": 1, "counts": {"input": 1}});
    for (section, expected, pointer) in [
        (
            json!({"time": {"timeline": ["2026-12-14T08:00:00Z"], "waits": {"a": 1.0}}}),
            json!({"time": {"waits": {"a": 1.0}}}),
            "/time/timeline",
        ),
        (
            json!({"time": {"wall": [5], "waits": {"a": 1.0}}}),
            json!({"time": {"waits": {"a": 1.0}}}),
            "/time/wall",
        ),
        (
            json!({"time": {"rounds": [["refute", 2], {"kind": "refute", "n": 1}]}}),
            json!({"time": {"rounds": [{"kind": "refute", "n": 1}]}}),
            "/time/rounds/0",
        ),
        (
            json!({"time": {"host_time": {"h1": [1], "h2": {"a": 1.0}}}}),
            json!({"time": {"host_time": {"h2": {"a": 1.0}}}}),
            "/time/host_time/h1",
        ),
        (
            json!({"time": {"host_time": {"h/1": [1], "h2": {"a": 1.0}}}}),
            json!({"time": {"host_time": {"h2": {"a": 1.0}}}}),
            "/time/host_time/h~11",
        ),
        (
            json!({"tokens": {"by_phase": {"refute": [10, 20], "b": {"input": 1}}}}),
            json!({"tokens": {"by_phase": {"b": {"input": 1}}}}),
            "/tokens/by_phase/refute",
        ),
        (
            json!({"tokens": {"by_activity": {"a": 7, "b": {"input": 1}}}}),
            json!({"tokens": {"by_activity": {"b": {"input": 1}}}}),
            "/tokens/by_activity/a",
        ),
        (
            json!({"tokens": {"rounds": [round, ["refute", 2, {"input": 1}]]}}),
            json!({"tokens": {"rounds": [round]}}),
            "/tokens/rounds/1",
        ),
        (
            json!({"tokens": {"rounds": [{"kind": "refute", "n": 2, "counts": [10, 20]}, round]}}),
            json!({"tokens": {"rounds": [{"kind": "refute", "n": 2, "counts": {}}, round]}}),
            "/tokens/rounds/0/counts",
        ),
        (
            json!({"tokens": {"by_tool": [["grep", 3], {"tool": "ok"}]}}),
            json!({"tokens": {"by_tool": [{"tool": "ok"}]}}),
            "/tokens/by_tool/0",
        ),
        (
            json!({"time": [{"picked_at": "x"}], "tokens": {"harness": "h"}}),
            json!({"tokens": {"harness": "h"}}),
            "/time",
        ),
        (
            json!({"time": {"by_phase": [1], "wall": {"total": 2.0}}}),
            json!({"time": {"wall": {"total": 2.0}}}),
            "/time/by_phase",
        ),
        (json!([{"wall": {"total": 2}}]), json!({}), ""),
    ] {
        let (read, dropped) = Statistics::read(section.clone());
        assert_eq!(serde_json::to_value(&read).unwrap(), expected, "{section}");
        assert_eq!(
            dropped,
            [Dropped {
                pointer: format!("/statistics{pointer}"),
                kind: DroppedKind::Refused,
                reason: "not a value this model reads".to_owned(),
            }],
            "{section}"
        );
    }
}

/// A null inside a list is named like any other. Mutations caught: lists not
/// entered, one left with nothing read as sent empty, and a null `counts`
/// removed, which loses every round.
#[test]
fn read_names_each_null_inside_a_list() {
    let (read, dropped) = read_json(&json!({
        "time": {"rounds": [null, {"kind": "refute", "n": 1, "seconds": null}]},
        "tokens": {
            "model": ["m", null],
            "harness": [null],
            "by_tool": [null],
            "rounds": [
                {"kind": "refute", "n": 1, "counts": {"input": null}},
                {"kind": "refute", "n": 2, "counts": null},
            ],
        },
    }));

    assert_eq!(
        read,
        json!({
            "time": {"rounds": [{"kind": "refute", "n": 1}]},
            "tokens": {
                "model": ["m"],
                "rounds": [
                    {"kind": "refute", "n": 1, "counts": {}},
                    {"kind": "refute", "n": 2, "counts": {}},
                ],
            },
        })
    );
    assert_eq!(
        dropped,
        [
            "/statistics/time/rounds/0",
            "/statistics/time/rounds/1/seconds",
            "/statistics/tokens/by_tool/0",
            "/statistics/tokens/harness/0",
            "/statistics/tokens/model/1",
            "/statistics/tokens/rounds/0/counts/input",
            "/statistics/tokens/rounds/1/counts",
        ]
    );
}

/// A list holding an item without a value it needs is refused whole, and the
/// null is named too. Mutations caught: lists not entered, and an item left
/// with nothing removed as if it had never been sent.
#[test]
fn read_refuses_a_list_whose_item_holds_a_null_it_needs() {
    for (key, list, item, needed) in [
        (
            "time",
            "rounds",
            json!({"kind": null, "n": null}),
            &["kind", "n"][..],
        ),
        (
            "time",
            "rounds",
            json!({"kind": "refute", "n": null}),
            &["n"],
        ),
        (
            "tokens",
            "by_tool",
            json!({"tool": null, "calls": 1}),
            &["tool"],
        ),
    ] {
        let fine = match key {
            "time" => json!({"kind": "refute", "n": 1}),
            _ => json!({"tool": "ok"}),
        };
        let (read, dropped) = read_json(&json!({ key: { list: [item, fine] } }));
        let at = format!("/statistics/{key}/{list}");
        let mut expected: Vec<String> = needed.iter().map(|n| format!("{at}/0/{n}")).collect();
        expected.push(at);
        assert_eq!((read, dropped), (json!({}), expected));
    }
}

/// An item refused after others went is named by its place in the list as it
/// was sent. Mutation caught: items counted in the list they are left in.
#[test]
fn read_names_a_list_item_by_the_place_it_was_sent_in() {
    let bad_round = json!({"kind": "refute", "n": 0, "counts": {}});
    let (read, dropped) = read_json(&json!({
        "time": {"rounds": [["refute", 1], {"kind": "refute", "n": 0}]},
        "tokens": {
            "model": [null, "m", "x\u{7}"],
            "by_tool": [null, {"tool": "ok"}, ["x"], {"tool": "x\u{7}"}],
            "rounds": [7, bad_round],
        },
    }));

    assert_eq!(
        read,
        json!({"tokens": {"model": ["m"], "by_tool": [{"tool": "ok"}]}})
    );
    assert_eq!(
        dropped,
        [
            "/statistics/time/rounds/0",
            "/statistics/tokens/by_tool/0",
            "/statistics/tokens/by_tool/2",
            "/statistics/tokens/model/0",
            "/statistics/tokens/rounds/0",
            "/statistics/time/rounds/1",
            "/statistics/tokens/model/2",
            "/statistics/tokens/rounds/1",
            "/statistics/tokens/by_tool/3",
        ]
    );
}

/// Mutations caught: a list whose items were all refused read as an empty
/// one, and a list given empty read as none.
#[test]
fn read_keeps_a_list_given_empty_but_not_one_whose_items_were_all_refused() {
    for (part, item) in [
        ("/statistics/time/rounds", json!({"kind": "refute", "n": 0})),
        (
            "/statistics/tokens/rounds",
            json!({"kind": "refute", "n": 0, "counts": {"input": 1}}),
        ),
        (
            "/statistics/tokens/by_tool",
            json!({"tool": "my\u{ad}tool", "calls": 3}),
        ),
    ] {
        let keys: Vec<&str> = part.split('/').skip(2).collect();
        let section = |list: Value| json!({ keys[0]: { keys[1]: list } });
        assert_eq!(
            read_json(&section(json!([item, item]))),
            (json!({}), vec![format!("{part}/0"), format!("{part}/1")]),
            "{part}"
        );
        assert_eq!(
            read_json(&section(json!([]))),
            (section(json!([])), vec![]),
            "{part}"
        );
    }
}

/// An object left with nothing is not read, at any depth, whether its values
/// were refused or it came empty; one that came empty is named only where the
/// schema takes no object. Mutations caught, per object: it read as a part
/// holding nothing; an empty object dropped before the typed read.
#[test]
fn read_keeps_no_object_that_holds_nothing() {
    for (section, named) in [
        (json!({"time": {}, "tokens": {}}), None),
        (json!({"time": {"timeline": {}}}), None),
        (
            json!({"time": {"timeline": {"picked_at": "x"}}}),
            Some("/picked_at"),
        ),
        (json!({"time": {"wall": {}}}), None),
        (json!({"time": {"wall": {"total": -1}}}), Some("/total")),
        (json!({"time": {"by_phase": {}}}), None),
        (json!({"time": {"by_phase": {"Bad": 1}}}), Some("/Bad")),
        (json!({"time": {"by_activity": {"Bad": 1}}}), Some("/Bad")),
        (json!({"time": {"waits": {"a": -1}}}), Some("/a")),
        (json!({"time": {"host_time": {"h": {}}}}), None),
        (
            json!({"time": {"host_time": {"h": {"a": -1}}}}),
            Some("/h/a"),
        ),
        (json!({"tokens": {"harness": "a\u{1b}"}}), Some("/harness")),
        (json!({"tokens": {"harness": {}}}), Some("/harness")),
        (json!({"tokens": {"by_phase": {"a": {}}}}), None),
        (
            json!({"tokens": {"by_phase": {"a": {"zz": 1}}}}),
            Some("/a/zz"),
        ),
        (
            json!({"tokens": {"by_activity": {"Bad": {"input": 1}}}}),
            Some("/Bad"),
        ),
    ] {
        let (read, dropped) = read_json(&section);
        assert_eq!(read, json!({}), "{section}");
        assert_eq!(dropped.len(), usize::from(named.is_some()), "{section}");
        assert!(
            dropped.iter().all(|d| d.ends_with(named.unwrap())),
            "{section}: {dropped:?}"
        );
    }
    let beside = json!({
        "time": {"by_phase": {"a": 1.0}, "wall": {"active": 0.0}},
        "tokens": {"rounds": [{"kind": "refute", "n": 1, "counts": {}}]},
    });
    let mut section = beside.clone();
    section["time"]["waits"] = json!({});
    section["time"]["by_phase"]["Bad"] = json!(1);
    section["tokens"]["by_phase"] = json!({"a": {}});
    assert_eq!(
        read_json(&section),
        (beside, vec!["/statistics/time/by_phase/Bad".to_owned()])
    );
}

/// The reason `fit` gives for a text it drops for a character.
const TEXT_REFUSAL: &str = "holds a control character other than tab, newline and carriage \
                            return, an invisible format character, or a line or paragraph separator";

/// Mutation caught: the character check removed from the text fit, which
/// keeps every string below.
#[test]
fn read_drops_text_holding_a_control_character() {
    let (one, dropped_one) = Statistics::read(json!({
        "tokens": {
            "harness": "a\u{1b}[31mb",
            "model": "m\u{7}",
            "by_tool": [{"tool": "ok\tname"}, {"tool": "x\u{0}y"}],
        },
    }));
    let (many, dropped_many) = Statistics::read(json!({
        "tokens": {"model": ["fine", "bad\u{1b}"]},
    }));

    let pointers = |d: &[mtui_types::report_document::statistics::Dropped]| {
        d.iter().map(|d| d.pointer.clone()).collect::<Vec<_>>()
    };
    let tokens = one.tokens.expect("the tab-holding tool is kept");
    assert_eq!(tokens.harness, None);
    assert_eq!(tokens.model, None);
    let tools: Vec<&str> = tokens
        .by_tool
        .iter()
        .flatten()
        .map(|t| t.tool.as_str())
        .collect();
    assert_eq!(tools, ["ok\tname"]);
    assert!(
        dropped_one.iter().all(|d| d.reason == TEXT_REFUSAL),
        "{dropped_one:?}"
    );
    assert_eq!(
        pointers(&dropped_one),
        [
            "/statistics/tokens/model",
            "/statistics/tokens/harness",
            "/statistics/tokens/by_tool/1",
        ]
    );
    assert_eq!(
        many.tokens.and_then(|t| t.model),
        Some(Model::Many(vec!["fine".to_owned()]))
    );
    assert_eq!(pointers(&dropped_many), ["/statistics/tokens/model/1"]);
}
