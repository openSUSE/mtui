//! Where a binary ships, by one product's product-composer files: which
//! top-level groups of `groups.yml` list it, which media
//! `default.productcompose` and `PackageHub.productcompose` compose it on, and
//! whether `unsorted.yml` holds it. Callers fetch the files; nothing here does
//! I/O.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::rc::Rc;

use serde::Serialize;
use serde_json::Value;

/// The package groups, in the product repository.
pub const GROUPS_PATH: &str = "000package-groups/groups.yml";
/// The product's composition.
pub const COMPOSE_PATH: &str = "000productcompose/default.productcompose";
/// The PackageHub module's composition; a product may lack it.
pub const PACKAGEHUB_PATH: &str = "PackageHub/PackageHub.productcompose";
/// Built binaries no group takes; a product may lack it.
pub const UNSORTED_PATH: &str = "000productcompose/unsorted.yml";

/// A composer file that could not be read as one.
#[derive(Debug, thiserror::Error)]
pub enum ComposerError {
    /// Not YAML.
    #[error("{file}: {source}")]
    Yaml {
        /// The file, as its repository path.
        file: &'static str,
        /// The parser's error.
        #[source]
        source: Box<serde_saphyr::Error>,
    },
    /// YAML, but not the shape the file has.
    #[error("{file}: {reason}")]
    Shape {
        /// The file, as its repository path.
        file: &'static str,
        /// What was expected.
        reason: String,
    },
}

/// One product's composer files, as fetched; `None` for a file the product
/// does not have.
#[derive(Debug, Clone, Copy)]
pub struct ProductFiles<'a> {
    /// [`GROUPS_PATH`].
    pub groups: &'a str,
    /// [`COMPOSE_PATH`].
    pub compose: &'a str,
    /// [`PACKAGEHUB_PATH`].
    pub packagehub: Option<&'a str>,
    /// [`UNSORTED_PATH`].
    pub unsorted: Option<&'a str>,
}

/// How a product's composer files route a binary, strongest first in
/// [`Ord`] reverse: a product composing it outranks one only listing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteClass {
    /// In no file read; binary names differ from source names, so this never
    /// means "not shipped".
    NotFound,
    /// Held in `unsorted.yml`: built, composed nowhere.
    Unsorted,
    /// In a group of `groups.yml` but on no medium of `default.productcompose`.
    ListedNotComposed,
    /// Composed only by `PackageHub.productcompose`.
    PackageHub,
    /// On a medium of `default.productcompose`.
    Composed,
}

impl fmt::Display for RouteClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotFound => "not found",
            Self::Unsorted => "unsorted",
            Self::ListedNotComposed => "listed, not composed",
            Self::PackageHub => "PackageHub",
            Self::Composed => "composed",
        })
    }
}

/// One product's answer for one binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductRoute {
    /// The class.
    pub class: RouteClass,
    /// The top-level groups of `groups.yml` listing it.
    pub groups: Vec<String>,
    /// The media composing it (a flavor's `product_directory_name`).
    pub media: Vec<String>,
}

/// The strongest class of `routes`; [`RouteClass::NotFound`] for none.
pub fn strongest<'a>(routes: impl IntoIterator<Item = &'a ProductRoute>) -> RouteClass {
    routes
        .into_iter()
        .map(|r| r.class)
        .max()
        .unwrap_or(RouteClass::NotFound)
}

/// One product's composer files, indexed by binary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProductIndex {
    groups: BTreeMap<String, BTreeSet<String>>,
    composed: BTreeMap<String, BTreeSet<String>>,
    packagehub: BTreeMap<String, BTreeSet<String>>,
    unsorted: BTreeSet<String>,
}

impl ProductIndex {
    /// Index `files`.
    ///
    /// # Errors
    ///
    /// [`ComposerError`] naming the first file that is not YAML of its shape.
    pub fn parse(files: &ProductFiles<'_>) -> Result<Self, ComposerError> {
        let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (group, items) in top_lists(GROUPS_PATH, files.groups)? {
            if group == "OUTPUT" {
                continue;
            }
            for binary in items.iter().filter_map(item_name) {
                groups.entry(binary).or_default().insert(group.clone());
            }
        }
        let unsorted = match files.unsorted {
            Some(text) => top_lists(UNSORTED_PATH, text)?
                .into_iter()
                .flat_map(|(_, items)| items)
                .filter_map(|i| item_name(&i))
                .collect(),
            None => BTreeSet::new(),
        };
        let packagehub = match files.packagehub {
            Some(text) => media(PACKAGEHUB_PATH, text)?,
            None => BTreeMap::new(),
        };
        Ok(Self {
            groups,
            composed: media(COMPOSE_PATH, files.compose)?,
            packagehub,
            unsorted,
        })
    }

    /// How these files route `binary`.
    #[must_use]
    pub fn route(&self, binary: &str) -> ProductRoute {
        let composed = self.composed.get(binary);
        let packagehub = self.packagehub.get(binary);
        let groups = self.groups.get(binary);
        let class = if composed.is_some() {
            RouteClass::Composed
        } else if packagehub.is_some() {
            RouteClass::PackageHub
        } else if groups.is_some() {
            RouteClass::ListedNotComposed
        } else if self.unsorted.contains(binary) {
            RouteClass::Unsorted
        } else {
            RouteClass::NotFound
        };
        let media: BTreeSet<&String> = composed.into_iter().chain(packagehub).flatten().collect();
        ProductRoute {
            class,
            groups: groups.into_iter().flatten().cloned().collect(),
            media: media.into_iter().cloned().collect(),
        }
    }
}

fn parse_yaml(file: &'static str, text: &str) -> Result<Value, ComposerError> {
    let options = serde_saphyr::options! {
        strict_booleans: true,
        budget: serde_saphyr::budget! { max_nodes: 5_000_000, max_events: 10_000_000 },
    };
    serde_saphyr::from_str_with_options::<Value>(text, options).map_err(|source| {
        ComposerError::Yaml {
            file,
            source: Box::new(source),
        }
    })
}

/// The top-level keys whose values are lists. An empty `unsorted.yml` has
/// none; an empty `groups.yml` is refused, as it would list no binary at all.
fn top_lists(file: &'static str, text: &str) -> Result<Vec<(String, Vec<Value>)>, ComposerError> {
    let map = match parse_yaml(file, text)? {
        Value::Object(map) => map,
        Value::Null if file == UNSORTED_PATH => return Ok(Vec::new()),
        _ => return Err(shape(file, "not a mapping".into())),
    };
    Ok(map
        .into_iter()
        .filter_map(|(k, v)| match v {
            Value::Array(items) => Some((k, items)),
            _ => None,
        })
        .collect())
}

/// A `groups.yml`/`unsorted.yml` item's package name: `name [comment]`, or
/// `name: [archs]`.
fn item_name(item: &Value) -> Option<String> {
    match item {
        Value::String(s) => s.split_whitespace().next().map(str::to_owned),
        Value::Number(n) => Some(n.to_string()),
        Value::Object(map) if map.len() == 1 => map.keys().next().cloned(),
        _ => None,
    }
}

/// A package spec's name: spaces dropped, cut at its version operator.
fn spec_name(spec: &str) -> String {
    let squeezed: String = spec.chars().filter(|c| *c != ' ').collect();
    match squeezed.find(['<', '>', '=']) {
        Some(at) => squeezed[..at].to_owned(),
        None => spec.to_owned(),
    }
}

/// `key`'s names, one or a list; `None` when unset. `Err` with the reason
/// when it holds anything else.
fn strings(key: &str, value: Option<&Value>) -> Result<Option<Vec<String>>, String> {
    let not_names = || format!("{key} is not a list of names");
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(vec![s.clone()])),
        Some(Value::Array(items)) => items
            .iter()
            .map(|i| i.as_str().map(str::to_owned).ok_or_else(not_names))
            .collect::<Result<_, _>>()
            .map(Some),
        Some(_) => Err(not_names()),
    }
}

/// `value` unless it is null or empty: product-composer's "unset".
fn set(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| match v {
        Value::Null => false,
        Value::Array(a) => !a.is_empty(),
        Value::String(s) => !s.is_empty(),
        _ => true,
    })
}

/// A packageset reference, `name [architecture=A] [flavor=F] [architecture=A]`,
/// against the current flavor and architecture; an empty `flavor=` keeps it.
fn set_ref<'r>(raw: &'r str, flavor: &'r str, arch: &'r str) -> (&'r str, &'r str, &'r str) {
    let mut words = raw.split_whitespace();
    let Some(name) = words.next() else {
        return (raw, flavor, arch);
    };
    let (mut first_arch, mut new_flavor, mut last_arch) = (None, None, None);
    for word in words {
        if let Some(a) = word.strip_prefix("architecture=").filter(|a| !a.is_empty()) {
            match (first_arch, new_flavor, last_arch) {
                (None, None, None) => first_arch = Some(a),
                (_, _, None) => last_arch = Some(a),
                _ => return (raw, flavor, arch),
            }
        } else if let Some(f) = word.strip_prefix("flavor=") {
            if new_flavor.is_some() || last_arch.is_some() {
                return (raw, flavor, arch);
            }
            new_flavor = Some(f);
        } else {
            return (raw, flavor, arch);
        }
    }
    let flavor = new_flavor.filter(|f| !f.is_empty()).unwrap_or(flavor);
    (name, flavor, last_arch.or(first_arch).unwrap_or(arch))
}

type Set = Rc<BTreeSet<String>>;

/// Sets a reference chain may nest; evaluation recurses once per link.
const MAX_DEPTH: usize = 100;

/// A `.productcompose` file's `packagesets`, evaluated per flavor and
/// architecture as product-composer does: one entry of a name applies when
/// its `flavors`/`architectures` admit them; `add` joins, then `sub` removes,
/// then `intersect` keeps. Each set is evaluated once, so a cycle is caught.
struct Packagesets<'a> {
    file: &'static str,
    entries: Vec<(&'a str, &'a Value)>,
    /// `None` while the set is being evaluated.
    done: HashMap<(String, String, String), Option<Set>>,
}

impl<'a> Packagesets<'a> {
    fn new(file: &'static str, list: &'a [Value]) -> Result<Self, ComposerError> {
        let entries = list
            .iter()
            .map(|entry| match entry.get("name") {
                None | Some(Value::Null) if entry.is_object() => Ok(("main", entry)),
                Some(Value::String(name)) => Ok((name.as_str(), entry)),
                _ => Err(shape(file, "a packageset is not a named mapping".into())),
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            file,
            entries,
            done: HashMap::new(),
        })
    }

    fn eval(
        &mut self,
        raw: &str,
        flavor: &str,
        arch: &str,
        depth: usize,
    ) -> Result<Set, ComposerError> {
        let (name, flavor, arch) = set_ref(raw, flavor, arch);
        let file = self.file;
        let fail = |reason: String| Err(shape(file, format!("package set {name}{reason}")));
        if name == "__all__" {
            return fail(" needs the build's binaries".into());
        }
        let key = (name.to_owned(), flavor.to_owned(), arch.to_owned());
        match self.done.get(&key) {
            Some(Some(set)) => return Ok(Rc::clone(set)),
            Some(None) => {
                return Err(shape(
                    file,
                    format!("cyclic definition of package set {name}"),
                ));
            }
            None => {}
        }
        if depth > MAX_DEPTH {
            return fail(format!(" is nested deeper than {MAX_DEPTH} sets"));
        }
        if !self.entries.iter().any(|(n, _)| *n == name) {
            return fail(" does not exist".into());
        }
        let names = |key: &str, value: Option<&Value>| {
            strings(key, value).map_err(|r| shape(file, format!("package set {name}: {r}")))
        };
        let mut entry = None;
        for (_, candidate) in self.entries.iter().filter(|(n, _)| *n == name) {
            let admits = |key: &str, want: &str| {
                names(key, set(candidate.get(key)))
                    .map(|v| v.is_none_or(|v| v.iter().any(|x| x == want)))
            };
            if (flavor.is_empty() || admits("flavors", flavor)?)
                && admits("architectures", arch)?
                && entry.replace(*candidate).is_some()
            {
                return fail(" is defined twice".into());
            }
        }
        self.done.insert(key.clone(), None);
        let mut out = BTreeSet::new();
        if let Some(entry) = entry {
            let packages = match entry.get("packages") {
                None | Some(Value::Null) => &[][..],
                Some(Value::Array(specs)) => specs,
                Some(_) => return fail(": packages is not a list".into()),
            };
            for spec in packages {
                let Some(spec) = spec.as_str() else {
                    return fail(": packages are not names".into());
                };
                out.insert(spec_name(spec));
            }
            for op in ["add", "sub", "intersect"] {
                for raw in names(op, entry.get(op))?.unwrap_or_default() {
                    let other = self.eval(&raw, flavor, arch, depth + 1)?;
                    // By name: a versioned `sub`/`intersect` reads as unversioned.
                    match op {
                        "add" => out.extend(other.iter().cloned()),
                        "sub" => out.retain(|p| !other.contains(p)),
                        _ => out.retain(|p| other.contains(p)),
                    }
                }
            }
        }
        let out = Rc::new(out);
        self.done.insert(key, Some(Rc::clone(&out)));
        Ok(out)
    }
}

fn shape(file: &'static str, reason: String) -> ComposerError {
    ComposerError::Shape { file, reason }
}

/// Binary -> the media a `.productcompose` file composes it on. A flavor
/// takes the file's value of each key it leaves unset or empty; its medium
/// is its `product_directory_name`, else its `name`, else its key (the file
/// for a file without flavors).
fn media(
    file: &'static str,
    text: &str,
) -> Result<BTreeMap<String, BTreeSet<String>>, ComposerError> {
    let doc = parse_yaml(file, text)?;
    let mut sets = match doc.get("packagesets") {
        Some(Value::Array(s)) => Packagesets::new(file, s)?,
        _ => return Err(shape(file, "no packagesets list".into())),
    };
    let names = |key: &str, value| strings(key, value).map_err(|r| shape(file, r));
    let top_content = match doc.get("content") {
        None => vec!["main".to_owned()],
        content => names("content", content)?.unwrap_or_default(),
    };
    let flavors: Vec<(&str, Option<&Value>)> = match doc.get("flavors") {
        Some(Value::Object(f)) if !f.is_empty() => {
            f.iter().map(|(k, v)| (k.as_str(), Some(v))).collect()
        }
        None | Some(Value::Null | Value::Object(_)) => vec![("", None)],
        _ => return Err(shape(file, "flavors is not a mapping".into())),
    };
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (key, flavor) in flavors {
        let value = |k: &str| set(flavor.and_then(|f| f.get(k))).or_else(|| set(doc.get(k)));
        let medium = ["product_directory_name", "name"]
            .iter()
            .find_map(|k| value(k).and_then(Value::as_str))
            .unwrap_or(if key.is_empty() { file } else { key });
        // A flavor's schema defaults `content` to `main`, so only an empty
        // one falls back to the file's.
        let content = match flavor.map(|f| f.get("content")) {
            Some(None) => vec!["main".to_owned()],
            Some(own @ Some(_)) => {
                names("content", set(own))?.unwrap_or_else(|| top_content.clone())
            }
            None => top_content.clone(),
        };
        for arch in names("architectures", value("architectures"))?.unwrap_or_default() {
            for name in &content {
                for binary in sets.eval(name, key, &arch, 0)?.iter() {
                    out.entry(binary.clone())
                        .or_default()
                        .insert(medium.to_owned());
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::composer::{SL_MICRO_6_2, SLES_16_0};

    fn index(files: &ProductFiles<'_>) -> ProductIndex {
        ProductIndex::parse(files).expect("fixture parses")
    }

    fn route(files: &ProductFiles<'_>, binary: &str) -> (RouteClass, Vec<String>, Vec<String>) {
        let r = index(files).route(binary);
        (r.class, r.groups, r.media)
    }

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn the_reference_binaries_route_as_captured_on_sles() {
        use RouteClass::*;
        let cases: [(&str, RouteClass, &[&str], &[&str]); 8] = [
            (
                "openssl-3",
                Composed,
                &["sles_common"],
                &[
                    "SLE-BCI-16.0",
                    "SLES-16.0",
                    "SLES-16.0-Full",
                    "SLES-SAP-16.0",
                ],
            ),
            (
                "crmsh",
                Composed,
                &["ha"],
                &["SLES-16.0-Full", "SLES-HA-16.0", "SLES-SAP-16.0"],
            ),
            (
                "SAPHanaSR-angi",
                Composed,
                &["sap"],
                &["SLES-16.0-Full", "SLES-SAP-16.0"],
            ),
            (
                "rsyslog-devel",
                Composed,
                &["sles_common"],
                &[
                    "SLE-BCI-16.0",
                    "SLES-16.0",
                    "SLES-16.0-Full",
                    "SLES-SAP-16.0",
                ],
            ),
            (
                "python-falcon-doc",
                ListedNotComposed,
                &["sles_common"],
                &[],
            ),
            ("tree-sitter-ruby", Unsorted, &[], &[]),
            ("PackageHub-release", PackageHub, &[], &["PackageHub-16.0"]),
            ("python-falcon", NotFound, &[], &[]),
        ];
        for (binary, class, groups, media) in cases {
            assert_eq!(
                route(&SLES_16_0, binary),
                (class, v(groups), v(media)),
                "{binary}"
            );
        }
    }

    #[test]
    fn the_reference_binaries_route_as_captured_on_sl_micro() {
        use RouteClass::*;
        let cases: [(&str, RouteClass, &[&str]); 5] = [
            (
                "openssl-3",
                Composed,
                &["SL-Micro-6.2", "SL-Micro-Packages-6.2"],
            ),
            ("crmsh", Unsorted, &[]),
            ("SAPHanaSR-angi", Unsorted, &[]),
            ("tree-sitter-ruby", Unsorted, &[]),
            ("rsyslog-devel", NotFound, &[]),
        ];
        for (binary, class, media) in cases {
            assert_eq!(
                route(&SL_MICRO_6_2, binary),
                (class, Vec::new(), v(media)),
                "{binary}"
            );
        }
    }

    /// Without the optional files their classes cannot be reached.
    #[test]
    fn a_missing_optional_file_is_read_as_absent() {
        let bare = ProductFiles {
            packagehub: None,
            unsorted: None,
            ..SLES_16_0
        };
        assert_eq!(
            index(&bare).route("tree-sitter-ruby").class,
            RouteClass::NotFound
        );
        assert_eq!(
            index(&bare).route("PackageHub-release").class,
            RouteClass::NotFound
        );
    }

    fn compose_only(compose: &str) -> ProductFiles<'_> {
        ProductFiles {
            groups: "{}",
            compose,
            packagehub: None,
            unsorted: None,
        }
    }

    #[test]
    fn sub_removes_and_intersect_keeps_and_flavors_filter() {
        let compose = r"
flavors:
  f:
    architectures: [x86_64]
    product_directory_name: M
packagesets:
- name: base
  packages: [a, b, c, d]
- name: drop
  packages: [b]
- name: only
  packages: [a, b, c]
- name: main
  add: [base]
  sub: [drop]
  intersect: [only]
- name: main
  flavors: [other]
  packages: [e]
";
        let hub = "flavors: {h: {architectures: [x86_64], product_directory_name: H}}\n\
                   packagesets:\n- {name: main, packages: [b]}";
        let files = ProductFiles {
            groups: "OUTPUT: [{d: {includes: [g]}}]\ng: [b, d]",
            compose,
            packagehub: Some(hub),
            unsorted: None,
        };
        let idx = index(&files);
        assert_eq!(idx.route("a").media, v(&["M"]));
        assert_eq!(idx.route("c").class, RouteClass::Composed);
        assert_eq!(idx.route("d").class, RouteClass::ListedNotComposed);
        assert_eq!(idx.route("d").groups, v(&["g"]));
        assert_eq!(idx.route("e").class, RouteClass::NotFound);
        let b = idx.route("b");
        assert_eq!((b.class, b.media), (RouteClass::PackageHub, v(&["H"])));
    }

    /// A binary both files compose is composed, on the media of both, and
    /// `unsorted.yml` holding a composed binary changes nothing.
    #[test]
    fn a_composed_binary_is_composed_whatever_else_holds_it() {
        let files = ProductFiles {
            groups: "{}",
            compose: "architectures: [x86_64]\nproduct_directory_name: M\n\
                      packagesets:\n- {name: main, packages: [both, kept]}",
            packagehub: Some(
                "architectures: [x86_64]\nproduct_directory_name: H\n\
                 packagesets:\n- {name: main, packages: [both, hub]}",
            ),
            unsorted: Some("unsorted: [kept, hub]"),
        };
        use RouteClass::*;
        let cases: [(&str, RouteClass, &[&str]); 3] = [
            ("both", Composed, &["H", "M"]),
            ("kept", Composed, &["M"]),
            ("hub", PackageHub, &["H"]),
        ];
        for (binary, class, media) in cases {
            assert_eq!(
                route(&files, binary),
                (class, Vec::new(), v(media)),
                "{binary}"
            );
        }
    }

    /// A binary a group lists is listed, though `unsorted.yml` holds it too.
    #[test]
    fn a_listed_binary_held_as_unsorted_is_listed() {
        let files = ProductFiles {
            groups: "g: [held]",
            unsorted: Some("unsorted: [held, loose]"),
            ..compose_only("architectures: [x86_64]\npackagesets:\n- {name: main}")
        };
        assert_eq!(
            route(&files, "held"),
            (RouteClass::ListedNotComposed, v(&["g"]), Vec::new())
        );
        assert_eq!(route(&files, "loose").0, RouteClass::Unsorted);
    }

    /// An empty or comment-only `unsorted.yml` has no entry; one of another
    /// shape, or an empty `groups.yml`, fails.
    #[test]
    fn only_an_empty_unsorted_file_has_no_entries() {
        let compose = "architectures: [x86_64]\nname: x\n\
                       packagesets:\n- {name: main, packages: [a]}";
        for empty in ["", "\n", "# nothing yet\n", "---\n"] {
            let files = ProductFiles {
                unsorted: Some(empty),
                ..compose_only(compose)
            };
            assert_eq!(
                route(&files, "a"),
                (RouteClass::Composed, Vec::new(), v(&["x"])),
                "{empty:?}"
            );
            let err = ProductIndex::parse(&ProductFiles {
                groups: empty,
                ..compose_only(compose)
            })
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                "000package-groups/groups.yml: not a mapping",
                "{empty:?}"
            );
        }
        let err = ProductIndex::parse(&ProductFiles {
            unsorted: Some("- a"),
            ..compose_only(compose)
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "000productcompose/unsorted.yml: not a mapping"
        );
        let err = ProductIndex::parse(&compose_only("")).unwrap_err();
        assert_eq!(
            err.to_string(),
            "000productcompose/default.productcompose: no packagesets list"
        );
    }

    /// A flavor takes the file's value for every key it leaves unset or
    /// empty, except `content`, which a flavor always has (`main`) unless it
    /// sets it empty.
    #[test]
    fn a_flavor_falls_back_to_the_files_values() {
        let compose = r"
name: P
product_directory_name: TOP
architectures: [x86_64]
content: [other]
flavors:
  f: {}
  g: {architectures: [], content: [], product_directory_name: G}
  h: {architectures: [aarch64], content: [extra], name: ''}
packagesets:
- {name: main, packages: [a]}
- {name: other, packages: [o]}
- {name: extra, flavors: [], architectures: [aarch64], packages: [x]}
";
        let idx = index(&compose_only(compose));
        assert_eq!(idx.route("a").media, v(&["TOP"]));
        assert_eq!(idx.route("o").media, v(&["G"]));
        assert_eq!(idx.route("x").media, v(&["TOP"]));
        let bare = "name: P\narchitectures: [x86_64]\npackagesets:\n- {name: main, packages: [a]}";
        assert_eq!(index(&compose_only(bare)).route("a").media, v(&["P"]));
        let unnamed = "architectures: [x86_64]\npackagesets:\n- {name: main, packages: [a]}";
        assert_eq!(
            index(&compose_only(unnamed)).route("a").media,
            v(&[COMPOSE_PATH])
        );
        let keyed = "flavors:\n  k: {architectures: [x86_64]}\n\
                     packagesets:\n- {name: main, packages: [a]}";
        assert_eq!(index(&compose_only(keyed)).route("a").media, v(&["k"]));
    }

    /// The reference and package grammar: an unnamed set is `main`, a
    /// reference may set `architecture=` and `flavor=` (empty keeps the
    /// flavor), a set may be limited to architectures, and a package spec
    /// may carry a version.
    #[test]
    fn references_and_specs_read_as_product_composer_reads_them() {
        let compose = r"
flavors:
  f: {architectures: [x86_64]}
packagesets:
- packages: ['openssl-3>=3.0', 'b = 1', c]
  add: [t flavor=, u architecture=aarch64]
  sub: [s architecture=aarch64]
- {name: main, architectures: [aarch64], packages: [nope]}
- {name: t, flavors: [f], packages: [tf]}
- {name: t, flavors: [g], packages: [tg]}
- {name: u, architectures: [aarch64], packages: [ua]}
- {name: s, architectures: [aarch64], packages: [c]}
- {name: s, architectures: [x86_64], packages: [b]}
";
        let idx = index(&compose_only(compose));
        for composed in ["openssl-3", "b", "tf", "ua"] {
            assert_eq!(
                idx.route(composed).class,
                RouteClass::Composed,
                "{composed}"
            );
        }
        for gone in ["c", "nope", "tg", "openssl-3>=3.0"] {
            assert_eq!(idx.route(gone).class, RouteClass::NotFound, "{gone}");
        }
    }

    #[test]
    fn a_set_product_composer_refuses_fails_the_file() {
        let bad = |sets: &str| {
            let compose = format!("flavors: {{f: {{architectures: [x]}}}}\npackagesets:\n{sets}");
            ProductIndex::parse(&compose_only(&compose))
                .unwrap_err()
                .to_string()
        };
        let file = "000productcompose/default.productcompose: ";
        for (sets, reason) in [
            (
                "- {name: main, add: [main], packages: [a]}",
                "cyclic definition of package set main",
            ),
            (
                "- {name: main, add: [nosuch]}",
                "package set nosuch does not exist",
            ),
            (
                "- {name: main, add: [__all__]}",
                "package set __all__ needs the build's binaries",
            ),
            (
                "- {name: main}\n- {name: main, flavors: [f]}",
                "package set main is defined twice",
            ),
            (
                "- {name: main, packages: [{a: [x]}]}",
                "package set main: packages are not names",
            ),
            (
                "- {name: main, packages: a}",
                "package set main: packages is not a list",
            ),
            (
                "- {name: main, packages: {a: [x]}}",
                "package set main: packages is not a list",
            ),
            (
                "- {name: main, add: [{a: b}]}",
                "package set main: add is not a list of names",
            ),
            (
                "- {name: main, add: [a]}\n- {name: a, sub: [1]}",
                "package set a: sub is not a list of names",
            ),
            (
                "- {name: main, intersect: {a: b}}",
                "package set main: intersect is not a list of names",
            ),
            (
                "- {name: main, architectures: [1]}",
                "package set main: architectures is not a list of names",
            ),
        ] {
            assert_eq!(bad(sets), format!("{file}{reason}"), "{sets}");
        }
        let top = |keys: &str| {
            let compose = format!("{keys}\npackagesets:\n- {{name: main, packages: [a]}}");
            ProductIndex::parse(&compose_only(&compose))
                .unwrap_err()
                .to_string()
        };
        for (keys, reason) in [
            ("architectures: [1]", "architectures is not a list of names"),
            (
                "architectures: [x]\ncontent: [{a: b}]",
                "content is not a list of names",
            ),
            (
                "flavors: {f: {architectures: [x, 2]}}",
                "architectures is not a list of names",
            ),
            (
                "flavors: {f: {architectures: [x], content: [main, 3]}}",
                "content is not a list of names",
            ),
        ] {
            assert_eq!(top(keys), format!("{file}{reason}"), "{keys}");
        }
    }

    /// A chain is followed [`MAX_DEPTH`] sets deep and refused past it.
    #[test]
    fn a_chain_past_the_depth_bound_fails_the_file() {
        let chain = |links: usize| {
            let mut compose = String::from("architectures: [x]\npackagesets:\n");
            for n in 0..links {
                compose += &format!("- {{name: s{n}, add: [s{}]}}\n", n + 1);
            }
            compose
                + &format!("- {{name: s{links}, packages: [deep]}}\n- {{name: main, add: [s0]}}")
        };
        let at_bound = chain(MAX_DEPTH - 1);
        assert_eq!(
            index(&compose_only(&at_bound)).route("deep").class,
            RouteClass::Composed
        );
        let err = ProductIndex::parse(&compose_only(&chain(MAX_DEPTH))).unwrap_err();
        assert_eq!(
            err.to_string(),
            "000productcompose/default.productcompose: package set s100 is nested deeper than \
             100 sets"
        );
        // A set already evaluated costs no recursion, so it is reused at any depth.
        let reused = format!("content: [s{MAX_DEPTH}, main]\n{}", chain(MAX_DEPTH));
        assert_eq!(
            index(&compose_only(&reused)).route("deep").class,
            RouteClass::Composed
        );
    }

    /// Each set is evaluated once per flavor and architecture, so neither a
    /// cycle nor a deep shared chain is re-walked.
    #[test]
    fn a_fanned_out_cycle_is_refused_at_once() {
        let compose = "flavors: {f: {architectures: [x]}}\npackagesets:\n\
                       - {name: main, add: [a, a]}\n- {name: a, add: [a, a]}";
        let started = std::time::Instant::now();
        let err = ProductIndex::parse(&compose_only(compose)).unwrap_err();
        assert!(
            err.to_string()
                .ends_with("cyclic definition of package set a"),
            "{err}"
        );
        let mut chain = String::from("flavors: {f: {architectures: [x]}}\npackagesets:\n");
        for n in 0..20 {
            chain += &format!("- {{name: s{n}, add: [s{m}, s{m}]}}\n", m = n + 1);
        }
        chain += "- {name: s20, packages: [deep]}\n- {name: main, add: [s0]}";
        let r = index(&compose_only(&chain)).route("deep");
        assert_eq!(r.class, RouteClass::Composed);
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(10), "{took:?}");
    }

    #[test]
    fn a_file_of_another_shape_names_itself() {
        let bad = |groups, compose| {
            ProductIndex::parse(&ProductFiles {
                groups,
                compose,
                packagehub: None,
                unsorted: None,
            })
            .unwrap_err()
            .to_string()
        };
        assert_eq!(
            bad("[a]", SLES_16_0.compose),
            "000package-groups/groups.yml: not a mapping"
        );
        assert_eq!(
            bad("{}", "flavors: {}"),
            "000productcompose/default.productcompose: no packagesets list"
        );
        assert!(bad("{", "").starts_with("000package-groups/groups.yml: "));
    }

    #[test]
    fn the_strongest_class_wins() {
        let r = |class| ProductRoute {
            class,
            groups: Vec::new(),
            media: Vec::new(),
        };
        assert_eq!(
            strongest(&[r(RouteClass::Unsorted), r(RouteClass::Composed)]),
            RouteClass::Composed
        );
        assert_eq!(
            strongest(&[r(RouteClass::ListedNotComposed), r(RouteClass::PackageHub)]),
            RouteClass::PackageHub
        );
        assert_eq!(strongest(&[]), RouteClass::NotFound);
        assert_eq!(
            RouteClass::ListedNotComposed.to_string(),
            "listed, not composed"
        );
    }
}
