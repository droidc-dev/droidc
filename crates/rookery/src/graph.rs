//! The unit dependency graph used by a manager to plan target starts.
//!
//! Loading a graph follows start dependencies (`Wants=`, `Requires=`, and related settings) and
//! dependency directories. Ordering relationships are recorded but do not cause another unit to be
//! loaded: `After=` alone does not start a unit.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::loader::{LoadState, LoadedUnit, Loader};
use crate::name::UnitName;

/// A relationship declared by a unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DependencyKind {
    Wants,
    Requires,
    Requisite,
    BindsTo,
    Upholds,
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
    /// Loads the `default.target` graph from the given search path.
    pub fn load_default_target(loader: &Loader) -> DependencyGraph {
        let root = UnitName::parse("default.target").expect("default.target is a valid unit name");
        DependencyGraph::load(loader, &root)
    }

    /// Loads the dependency graph rooted at `root`.
    pub fn load(loader: &Loader, root: &UnitName) -> DependencyGraph {
        let first = loader.load(root);
        let root = first.id.clone();
        let mut units = BTreeMap::new();
        let mut queue = VecDeque::new();
        let mut queued = BTreeSet::new();
        let mut expanded = BTreeSet::new();
        let mut dependencies = BTreeSet::new();
        let mut warnings = Vec::new();
        units.insert(root.clone(), first);
        queue.push_back(root.clone());
        queued.insert(root.clone());

        while let Some(name) = queue.pop_front() {
            if !expanded.insert(name.clone()) {
                continue;
            }
            let Some(unit) = units.get(&name).cloned() else {
                continue;
            };
            if unit.state != LoadState::Loaded {
                continue;
            }

            for kind in [
                DependencyKind::Wants,
                DependencyKind::Requires,
                DependencyKind::Requisite,
                DependencyKind::BindsTo,
                DependencyKind::Upholds,
            ] {
                for assignment in unit.list("Unit", kind.key()) {
                    let Some(names) = crate::syntax::split_words(&assignment.value) else {
                        warnings.push(GraphWarning {
                            unit: unit.id.clone(),
                            key: kind.key().to_string(),
                            value: assignment.value.clone(),
                            message: "unterminated quoted dependency list".into(),
                        });
                        continue;
                    };
                    for value in names {
                        add_start_dependency(
                            loader,
                            &unit,
                            kind,
                            &value,
                            &mut units,
                            &mut queue,
                            &mut queued,
                            &mut dependencies,
                            &mut warnings,
                        );
                    }
                }
            }

            for (kind, names) in [
                (DependencyKind::Wants, unit.wants_dir.as_slice()),
                (DependencyKind::Requires, unit.requires_dir.as_slice()),
                (DependencyKind::Upholds, unit.upholds_dir.as_slice()),
            ] {
                for dependency in names {
                    add_start_dependency(
                        loader,
                        &unit,
                        kind,
                        &dependency.to_string(),
                        &mut units,
                        &mut queue,
                        &mut queued,
                        &mut dependencies,
                        &mut warnings,
                    );
                }
            }

            for kind in [DependencyKind::After, DependencyKind::Before] {
                for assignment in unit.list("Unit", kind.key()) {
                    let Some(names) = crate::syntax::split_words(&assignment.value) else {
                        warnings.push(GraphWarning {
                            unit: unit.id.clone(),
                            key: kind.key().to_string(),
                            value: assignment.value.clone(),
                            message: "unterminated quoted ordering list".into(),
                        });
                        continue;
                    };
                    for value in names {
                        match UnitName::parse(&value) {
                            Ok(to) => {
                                dependencies.insert(Dependency {
                                    from: unit.id.clone(),
                                    to,
                                    kind,
                                });
                            }
                            Err(error) => warnings.push(GraphWarning {
                                unit: unit.id.clone(),
                                key: kind.key().to_string(),
                                value,
                                message: error.to_string(),
                            }),
                        }
                    }
                }
            }
        }

        DependencyGraph {
            root,
            units,
            dependencies: dependencies.into_iter().collect(),
            warnings,
        }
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

#[allow(clippy::too_many_arguments)]
fn add_start_dependency(
    loader: &Loader,
    from: &LoadedUnit,
    kind: DependencyKind,
    value: &str,
    units: &mut BTreeMap<UnitName, LoadedUnit>,
    queue: &mut VecDeque<UnitName>,
    queued: &mut BTreeSet<UnitName>,
    dependencies: &mut BTreeSet<Dependency>,
    warnings: &mut Vec<GraphWarning>,
) {
    let requested = match UnitName::parse(value) {
        Ok(name) => name,
        Err(error) => {
            warnings.push(GraphWarning {
                unit: from.id.clone(),
                key: kind.key().to_string(),
                value: value.to_string(),
                message: error.to_string(),
            });
            return;
        }
    };
    let loaded = loader.load(&requested);
    let to = loaded.id.clone();
    if !units.contains_key(&to) {
        units.insert(to.clone(), loaded);
    }
    if kind.starts_unit() && queued.insert(to.clone()) {
        queue.push_back(to.clone());
    }
    dependencies.insert(Dependency {
        from: from.id.clone(),
        to,
        kind,
    });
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
        assert_eq!(graph.units().len(), 5);
        assert!(graph.unit(&name("network.target")).is_none());
        assert!(graph.unit(&name("not-started.service")).is_none());
        assert!(graph.dependencies().contains(&Dependency {
            from: name("default.target"),
            to: name("base.service"),
            kind: DependencyKind::Requires,
        }));
        assert!(graph.dependencies().contains(&Dependency {
            from: name("default.target"),
            to: name("already.service"),
            kind: DependencyKind::Requisite,
        }));
        assert!(graph.dependencies().contains(&Dependency {
            from: name("default.target"),
            to: name("network.target"),
            kind: DependencyKind::After,
        }));
        assert!(graph.dependencies().contains(&Dependency {
            from: name("base.service"),
            to: name("helper.service"),
            kind: DependencyKind::Wants,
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

        assert_eq!(graph.units().len(), 5);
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
            "[Unit]\nWants=bad.service*\nAfter=bad\n",
        );

        let graph = DependencyGraph::load_default_target(&loader);

        assert_eq!(graph.warnings().len(), 2);
        assert_eq!(graph.warnings()[0].unit, name("default.target"));
    }
}
