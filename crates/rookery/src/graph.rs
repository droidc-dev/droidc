//! The unit dependency graph used by a manager to plan target starts.
//!
//! Loading a graph follows start dependencies (`Wants=`, `Requires=`, and related settings) and
//! dependency directories. Ordering relationships are recorded but do not cause another unit to be
//! loaded: `After=` alone does not start a unit.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::loader::{LoadState, LoadedUnit, Loader};
use crate::name::{UnitName, UnitType};
use crate::paths::Scope;
use crate::specifier::{self, SpecContext};

/// A relationship declared by a unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DependencyKind {
    Wants,
    Requires,
    Requisite,
    BindsTo,
    Upholds,
    PartOf,
    Conflicts,
    OnFailure,
    OnSuccess,
    PropagatesReloadTo,
    ReloadPropagatedFrom,
    After,
    Before,
}

impl DependencyKind {
    fn key(self) -> &'static str {
        match self {
            DependencyKind::Wants => "Wants",
            DependencyKind::Requires => "Requires",
            DependencyKind::Requisite => "Requisite",
            DependencyKind::BindsTo => "BindsTo",
            DependencyKind::Upholds => "Upholds",
            DependencyKind::PartOf => "PartOf",
            DependencyKind::Conflicts => "Conflicts",
            DependencyKind::OnFailure => "OnFailure",
            DependencyKind::OnSuccess => "OnSuccess",
            DependencyKind::PropagatesReloadTo => "PropagatesReloadTo",
            DependencyKind::ReloadPropagatedFrom => "ReloadPropagatedFrom",
            DependencyKind::After => "After",
            DependencyKind::Before => "Before",
        }
    }

    fn starts_unit(self) -> bool {
        matches!(
            self,
            DependencyKind::Wants
                | DependencyKind::Requires
                | DependencyKind::BindsTo
                | DependencyKind::Upholds
        )
    }
}

/// A directed relationship; `from` is the declaring unit and `to` is the referenced unit.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Dependency {
    pub from: UnitName,
    pub to: UnitName,
    pub kind: DependencyKind,
    /// True for relationships added by the manager rather than declared by the unit.
    pub implicit: bool,
}

/// A malformed dependency reference ignored while building a graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphWarning {
    pub unit: UnitName,
    pub key: String,
    pub value: String,
    pub message: String,
}

/// Units reached through start dependencies or requisite checks, plus their ordering edges.
///
/// Missing and masked units are retained in `units` so the job engine can report or fail them
/// according to the relationship that introduced them. Dependencies are keyed by the canonical
/// unit name after alias resolution.
#[derive(Clone, Debug)]
pub struct DependencyGraph {
    root: UnitName,
    units: BTreeMap<UnitName, LoadedUnit>,
    dependencies: Vec<Dependency>,
    warnings: Vec<GraphWarning>,
}

impl DependencyGraph {
    /// Loads the system manager's `default.target` graph from the given search path.
    pub fn load_default_target(loader: &Loader) -> DependencyGraph {
        let root = UnitName::parse("default.target").expect("default.target is a valid unit name");
        DependencyGraph::load(loader, &root)
    }

    /// Loads the system manager's dependency graph rooted at `root`.
    pub fn load(loader: &Loader, root: &UnitName) -> DependencyGraph {
        Self::load_with_scope(loader, root, Scope::System)
    }

    /// Loads a graph for the given manager scope.
    pub fn load_with_scope(loader: &Loader, root: &UnitName, scope: Scope) -> DependencyGraph {
        GraphBuilder::new(loader, root, scope).finish()
    }

    pub fn root(&self) -> &UnitName {
        &self.root
    }

    pub fn units(&self) -> &BTreeMap<UnitName, LoadedUnit> {
        &self.units
    }

    pub fn unit(&self, name: &UnitName) -> Option<&LoadedUnit> {
        self.units.get(name)
    }

    pub fn dependencies(&self) -> &[Dependency] {
        &self.dependencies
    }

    pub fn warnings(&self) -> &[GraphWarning] {
        &self.warnings
    }
}

struct GraphBuilder<'a> {
    loader: &'a Loader,
    scope: Scope,
    root: UnitName,
    units: BTreeMap<UnitName, LoadedUnit>,
    queue: VecDeque<UnitName>,
    queued: BTreeSet<UnitName>,
    dependencies: BTreeSet<Dependency>,
    warnings: Vec<GraphWarning>,
}

impl<'a> GraphBuilder<'a> {
    fn new(loader: &'a Loader, root: &UnitName, scope: Scope) -> Self {
        let first = loader.load(root);
        let root = first.id.clone();
        Self {
            loader,
            scope,
            units: BTreeMap::from([(root.clone(), first)]),
            queue: VecDeque::from([root.clone()]),
            queued: BTreeSet::from([root.clone()]),
            root,
            dependencies: BTreeSet::new(),
            warnings: Vec::new(),
        }
    }

    fn finish(mut self) -> DependencyGraph {
        while let Some(name) = self.queue.pop_front() {
            let unit = self.units[&name].clone();
            if unit.state != LoadState::Loaded {
                continue;
            }
            let mut context = SpecContext::for_unit(unit.id.clone(), self.scope);
            context.fragment = unit.fragment.clone();
            for kind in [
                DependencyKind::Wants,
                DependencyKind::Requires,
                DependencyKind::Requisite,
                DependencyKind::BindsTo,
                DependencyKind::Upholds,
                DependencyKind::PartOf,
                DependencyKind::Conflicts,
                DependencyKind::OnFailure,
                DependencyKind::OnSuccess,
                DependencyKind::PropagatesReloadTo,
                DependencyKind::ReloadPropagatedFrom,
                DependencyKind::After,
                DependencyKind::Before,
            ] {
                for assignment in unit.list("Unit", kind.key()) {
                    let Some(words) = crate::syntax::split_words(&assignment.value) else {
                        self.warn(
                            &unit,
                            kind,
                            &assignment.value,
                            "unterminated quoted dependency list",
                        );
                        continue;
                    };
                    for word in words {
                        match specifier::expand(&word, &context) {
                            Ok(value) => self.add_dependency(&unit, kind, &value, false),
                            Err(error) => self.warn(&unit, kind, &word, &error.to_string()),
                        }
                    }
                }
            }
            for (kind, names) in [
                (DependencyKind::Wants, &unit.wants_dir),
                (DependencyKind::Requires, &unit.requires_dir),
                (DependencyKind::Upholds, &unit.upholds_dir),
            ] {
                for dependency in names {
                    self.add_dependency(&unit, kind, &dependency.to_string(), false);
                }
            }
            if unit.bool("Unit", "DefaultDependencies").unwrap_or(true) {
                self.add_defaults(&unit);
            }
        }
        DependencyGraph {
            root: self.root,
            units: self.units,
            dependencies: self.dependencies.into_iter().collect(),
            warnings: self.warnings,
        }
    }

    fn warn(&mut self, from: &LoadedUnit, kind: DependencyKind, value: &str, message: &str) {
        self.warnings.push(GraphWarning {
            unit: from.id.clone(),
            key: kind.key().to_string(),
            value: value.to_string(),
            message: message.to_string(),
        });
    }

    fn add_dependency(
        &mut self,
        from: &LoadedUnit,
        kind: DependencyKind,
        value: &str,
        implicit: bool,
    ) {
        let requested = match UnitName::parse(value) {
            Ok(name) => name,
            Err(error) => {
                self.warn(from, kind, value, &error.to_string());
                return;
            }
        };
        let loaded = self.loader.load(&requested);
        let to = loaded.id.clone();
        if implicit && to == from.id {
            return;
        }
        if kind.starts_unit()
            || matches!(
                kind,
                DependencyKind::Requisite | DependencyKind::OnFailure | DependencyKind::OnSuccess
            )
        {
            if kind.starts_unit() && !self.queued.contains(&to) {
                self.units.insert(to.clone(), loaded);
            } else {
                self.units.entry(to.clone()).or_insert(loaded);
            }
        }
        if kind.starts_unit() && self.queued.insert(to.clone()) {
            self.queue.push_back(to.clone());
        }
        self.dependencies.insert(Dependency {
            from: from.id.clone(),
            to,
            kind,
            implicit,
        });
    }

    fn add_defaults(&mut self, unit: &LoadedUnit) {
        if unit.id.ty() == UnitType::Service {
            if self.scope == Scope::System {
                self.add_dependency(unit, DependencyKind::Requires, "sysinit.target", true);
                self.add_dependency(unit, DependencyKind::After, "sysinit.target", true);
            } else {
                self.add_dependency(unit, DependencyKind::Requires, "basic.target", true);
            }
            self.add_dependency(unit, DependencyKind::After, "basic.target", true);
        }
        if matches!(unit.id.ty(), UnitType::Service | UnitType::Target) {
            self.add_dependency(unit, DependencyKind::Conflicts, "shutdown.target", true);
            self.add_dependency(unit, DependencyKind::Before, "shutdown.target", true);
        }
        if unit.id.ty() == UnitType::Target {
            let names: Vec<_> = self
                .dependencies
                .iter()
                .filter(|edge| {
                    edge.from == unit.id
                        && matches!(edge.kind, DependencyKind::Wants | DependencyKind::Requires)
                })
                .map(|edge| edge.to.to_string())
                .collect();
            for name in names {
                self.add_dependency(unit, DependencyKind::After, &name, true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::testdir::TempDir;
    use crate::paths::SearchPath;

    fn setup() -> (TempDir, Loader) {
        let t = TempDir::new();
        let units = t.path().join("units");
        std::fs::create_dir_all(&units).unwrap();
        let loader = Loader::new(SearchPath::from_dirs([units]));
        (t, loader)
    }

    fn name(value: &str) -> UnitName {
        UnitName::parse(value).unwrap()
    }

    #[test]
    fn loads_default_target_dependencies_and_ordering_without_starting_after_units() {
        let (t, loader) = setup();
        t.write(
            "units/default.target",
            "[Unit]\nWants=optional.target\nRequires=base.service\nRequisite=already.service\nAfter=network.target\n",
        );
        t.write("units/base.service", "[Unit]\nWants=helper.service\n");
        t.write("units/optional.target", "[Unit]\n");
        t.write("units/helper.service", "[Unit]\n");
        t.write(
            "units/already.service",
            "[Unit]\nWants=not-started.service\n",
        );
        t.write("units/network.target", "[Unit]\n");

        let graph = DependencyGraph::load_default_target(&loader);

        assert_eq!(graph.root(), &name("default.target"));
        assert_eq!(graph.units().len(), 6);
        assert!(graph.unit(&name("network.target")).is_none());
        assert!(graph.unit(&name("not-started.service")).is_none());
        assert!(graph.dependencies().contains(&Dependency {
            from: name("default.target"),
            to: name("base.service"),
            kind: DependencyKind::Requires,
            implicit: false,
        }));
        assert!(graph.dependencies().contains(&Dependency {
            from: name("default.target"),
            to: name("already.service"),
            kind: DependencyKind::Requisite,
            implicit: false,
        }));
        assert!(graph.dependencies().contains(&Dependency {
            from: name("default.target"),
            to: name("network.target"),
            kind: DependencyKind::After,
            implicit: false,
        }));
        assert!(graph.dependencies().contains(&Dependency {
            from: name("base.service"),
            to: name("helper.service"),
            kind: DependencyKind::Wants,
            implicit: false,
        }));
    }

    #[test]
    fn dependency_directories_include_masked_units_and_cycles_terminate() {
        let (t, loader) = setup();
        t.write("units/default.target", "[Unit]\nRequires=base.service\n");
        t.write("units/helper.service", "[Unit]\n");
        t.link(
            "units/default.target.wants/helper.service",
            t.path().join("units/helper.service"),
        );
        t.link(
            "units/default.target.requires/missing.service",
            t.path().join("missing.service"),
        );
        t.link("units/masked.service", "/dev/null");
        t.write(
            "units/base.service",
            "[Unit]\nRequires=default.target masked.service\n",
        );

        let graph = DependencyGraph::load(&loader, &name("default.target"));

        assert_eq!(graph.units().len(), 6);
        assert_eq!(
            graph.unit(&name("masked.service")).unwrap().state,
            LoadState::Masked
        );
        assert_eq!(
            graph.unit(&name("missing.service")).unwrap().state,
            LoadState::NotFound
        );
        assert!(graph.dependencies().iter().any(|edge| {
            edge.from == name("default.target")
                && edge.to == name("helper.service")
                && edge.kind == DependencyKind::Wants
        }));
        assert!(graph.dependencies().iter().any(|edge| {
            edge.from == name("default.target")
                && edge.to == name("missing.service")
                && edge.kind == DependencyKind::Requires
        }));
    }

    #[test]
    fn malformed_dependency_references_are_reported() {
        let (t, loader) = setup();
        t.write(
            "units/default.target",
            "[Unit]\nWants=bad.service*\nAfter=bad\nBefore=\"unterminated\n",
        );

        let graph = DependencyGraph::load_default_target(&loader);

        assert_eq!(
            graph.warnings(),
            &[
                GraphWarning {
                    unit: name("default.target"),
                    key: "Wants".into(),
                    value: "bad.service*".into(),
                    message: "unknown unit type 'service*'".into(),
                },
                GraphWarning {
                    unit: name("default.target"),
                    key: "After".into(),
                    value: "bad".into(),
                    message: "unit name has no type suffix".into(),
                },
                GraphWarning {
                    unit: name("default.target"),
                    key: "Before".into(),
                    value: "\"unterminated".into(),
                    message: "unterminated quoted dependency list".into(),
                },
            ]
        );
    }

    #[test]
    fn records_lifecycle_relationships_without_starting_their_units() {
        let (t, loader) = setup();
        t.write("units/default.target", "[Unit]\nDefaultDependencies=no\nPartOf=part.service\nConflicts=conflict.service\nOnFailure=failure.service\nOnSuccess=success.service\nPropagatesReloadTo=reload.service\nReloadPropagatedFrom=source.service\n");
        for unit in ["failure.service", "success.service"] {
            t.write(
                &format!("units/{unit}"),
                "[Unit]\nWants=not-started.service\n",
            );
        }
        let graph = DependencyGraph::load_default_target(&loader);
        for (kind, target, loaded) in [
            (DependencyKind::PartOf, "part.service", false),
            (DependencyKind::Conflicts, "conflict.service", false),
            (DependencyKind::OnFailure, "failure.service", true),
            (DependencyKind::OnSuccess, "success.service", true),
            (DependencyKind::PropagatesReloadTo, "reload.service", false),
            (
                DependencyKind::ReloadPropagatedFrom,
                "source.service",
                false,
            ),
        ] {
            assert!(
                graph.dependencies().contains(&Dependency {
                    from: name("default.target"),
                    to: name(target),
                    kind,
                    implicit: false,
                }),
                "{kind:?}"
            );
            assert_eq!(graph.unit(&name(target)).is_some(), loaded, "{kind:?}");
        }
        assert!(graph.unit(&name("not-started.service")).is_none());
    }

    #[test]
    fn adds_default_dependencies_and_respects_opt_out() {
        let (t, loader) = setup();
        t.write(
            "units/default.target",
            "[Unit]\nWants=foo.service\nRequires=bar.service\n",
        );
        t.write("units/foo.service", "[Unit]\n");
        t.write("units/bar.service", "[Unit]\nDefaultDependencies=no\n");
        let graph = DependencyGraph::load_default_target(&loader);
        for (from, kind, to) in [
            ("default.target", DependencyKind::After, "foo.service"),
            ("default.target", DependencyKind::After, "bar.service"),
            (
                "default.target",
                DependencyKind::Conflicts,
                "shutdown.target",
            ),
            ("default.target", DependencyKind::Before, "shutdown.target"),
            ("foo.service", DependencyKind::Requires, "sysinit.target"),
            ("foo.service", DependencyKind::After, "sysinit.target"),
            ("foo.service", DependencyKind::After, "basic.target"),
            ("foo.service", DependencyKind::Conflicts, "shutdown.target"),
            ("foo.service", DependencyKind::Before, "shutdown.target"),
        ] {
            assert!(
                graph.dependencies().contains(&Dependency {
                    from: name(from),
                    to: name(to),
                    kind,
                    implicit: true,
                }),
                "{from} {kind:?} {to}"
            );
        }
        assert!(graph.unit(&name("sysinit.target")).is_some());
        assert!(!graph
            .dependencies()
            .iter()
            .any(|e| e.from == name("bar.service") && e.implicit));
    }

    #[test]
    fn expands_specifiers_and_resolves_ordering_aliases() {
        let (t, loader) = setup();
        t.write("units/demo@.service", "[Unit]\nDefaultDependencies=no\nWants=helper@%i.service\nRequires=%N-setup.service\nAfter=alias@%i.service bad%q.service\nBefore=other@%i.service\n");
        t.write("units/helper@.service", "[Unit]\nDefaultDependencies=no\n");
        t.write(
            "units/demo@blue-setup.service",
            "[Unit]\nDefaultDependencies=no\n",
        );
        t.write(
            "units/real@blue.service",
            "[Unit]\nDefaultDependencies=no\n",
        );
        t.link(
            "units/alias@blue.service",
            t.path().join("units/real@blue.service"),
        );
        let graph = DependencyGraph::load(&loader, &name("demo@blue.service"));
        for (kind, to) in [
            (DependencyKind::Wants, "helper@blue.service"),
            (DependencyKind::Requires, "demo@blue-setup.service"),
            (DependencyKind::After, "real@blue.service"),
            (DependencyKind::Before, "other@blue.service"),
        ] {
            assert!(graph.dependencies().contains(&Dependency {
                from: name("demo@blue.service"),
                to: name(to),
                kind,
                implicit: false,
            }));
        }
        assert!(graph.unit(&name("real@blue.service")).is_none());
        assert_eq!(
            graph.warnings(),
            &[GraphWarning {
                unit: name("demo@blue.service"),
                key: "After".into(),
                value: "bad%q.service".into(),
                message: "unknown specifier %q".into(),
            }]
        );
    }

    #[test]
    fn user_scope_does_not_require_system_sysinit() {
        let (t, loader) = setup();
        t.write("units/user.service", "[Unit]\n");
        let graph = DependencyGraph::load_with_scope(&loader, &name("user.service"), Scope::User);
        assert!(graph.unit(&name("sysinit.target")).is_none());
        assert!(graph.unit(&name("basic.target")).is_some());
        assert!(graph.dependencies().contains(&Dependency {
            from: name("user.service"),
            to: name("basic.target"),
            kind: DependencyKind::Requires,
            implicit: true,
        }));
        assert!(graph.dependencies().contains(&Dependency {
            from: name("user.service"),
            to: name("basic.target"),
            kind: DependencyKind::After,
            implicit: true,
        }));
    }

    #[test]
    fn start_alias_loads_its_dropins_after_handler_reference() {
        let (t, loader) = setup();
        t.write(
            "units/default.target",
            "[Unit]\nDefaultDependencies=no\nOnFailure=real.service\nWants=other.service\n",
        );
        t.write(
            "units/other.service",
            "[Unit]\nDefaultDependencies=no\nWants=alias.service\n",
        );
        t.write("units/real.service", "[Unit]\nDefaultDependencies=no\n");
        t.link("units/alias.service", t.path().join("units/real.service"));
        t.write(
            "units/alias.service.d/extra.conf",
            "[Unit]\nWants=extra.service\n",
        );
        let graph = DependencyGraph::load_default_target(&loader);
        assert!(graph.dependencies().contains(&Dependency {
            from: name("real.service"),
            to: name("extra.service"),
            kind: DependencyKind::Wants,
            implicit: false,
        }));
    }
}
