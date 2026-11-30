use std::{collections::BTreeSet, fmt};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Scope {
    #[default]
    Project,
    All,
    Named(BTreeSet<String>),
}

#[derive(Debug)]
pub(crate) struct ScopeError(pub(crate) String);

impl fmt::Display for ScopeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ScopeError {}

impl Scope {
    pub(crate) fn parse(text: Option<&str>) -> Result<Self, ScopeError> {
        match text.map(str::trim) {
            None => Ok(Self::Project),
            Some(scope) if scope.eq_ignore_ascii_case("project") => Ok(Self::Project),
            Some(scope) if scope.eq_ignore_ascii_case("all") => Ok(Self::All),
            Some(names) => names
                .split(',')
                .map(str::trim)
                .map(|name| {
                    crate::storage::registry::validate_name(name)
                        .map_err(|error| ScopeError(format!("invalid search scope: {error}")))?;
                    Ok(name.to_ascii_lowercase())
                })
                .collect::<Result<_, _>>()
                .map(Self::Named),
        }
    }
}

#[cfg(feature = "inference")]
#[derive(Debug)]
pub(crate) struct RepositorySearchError {
    pub(crate) name: String,
    error: Box<dyn std::error::Error>,
}

#[cfg(feature = "inference")]
impl fmt::Display for RepositorySearchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "repository '{}': {}", self.name, self.error)
    }
}

#[cfg(feature = "inference")]
impl std::error::Error for RepositorySearchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

#[cfg(feature = "inference")]
pub(crate) struct SearchRoot {
    pub(crate) key: String,
    pub(crate) name: String,
    pub(crate) in_project: bool,
}

#[cfg(feature = "inference")]
impl SearchRoot {
    pub(crate) fn context(
        &self,
        scope: &Scope,
        error: Box<dyn std::error::Error>,
    ) -> Box<dyn std::error::Error> {
        if *scope == Scope::Project {
            error
        } else {
            RepositorySearchError {
                name: self.name.clone(),
                error,
            }
            .into()
        }
    }

    pub(crate) fn summary_key(&self, directory: &str, scope: &Scope) -> String {
        if *scope == Scope::Project {
            directory.to_owned()
        } else {
            format!("{}:{directory}", self.name)
        }
    }

    pub(crate) fn scope_note(scope: &Scope, roots: &[Self]) -> Option<&'static str> {
        (*scope == Scope::All && !roots.iter().any(|root| root.in_project))
            .then_some("Scope all skips the current project because it has no registered snapshot")
    }

    pub(crate) fn for_scope(
        location: &crate::location::Location,
        scope: &Scope,
    ) -> Result<Vec<Self>, Box<dyn std::error::Error>> {
        let project = &location.key;
        if *scope == Scope::Project {
            let registry = crate::storage::registry::project_repositories(location.target())?;
            let basename = location
                .root
                .path()
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or("project");
            let name = registry
                .iter()
                .find(|entry| entry.repository.root == *project)
                .map(|entry| entry.repository.name.clone())
                .unwrap_or_else(|| {
                    if registry
                        .iter()
                        .any(|entry| entry.repository.name.eq_ignore_ascii_case(basename))
                    {
                        "project".to_owned()
                    } else {
                        basename.to_owned()
                    }
                });
            return Ok(vec![Self {
                key: project.clone(),
                name,
                in_project: true,
            }]);
        }
        let registry = crate::storage::registry::repositories(location.target())?;
        if let Scope::Named(names) = scope {
            for name in names {
                let entry = registry
                    .iter()
                    .find(|entry| entry.repository.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| ScopeError(format!("repository '{name}' is not registered")))?;
                if !entry.indexed {
                    return Err(ScopeError(format!(
                        "repository '{name}' has no snapshot. Run cidx index first"
                    ))
                    .into());
                }
            }
        }
        Ok(registry
            .into_iter()
            .filter(|entry| {
                entry.indexed
                    && match scope {
                        Scope::Named(names) => {
                            names.contains(&entry.repository.name.to_ascii_lowercase())
                        }
                        Scope::All | Scope::Project => true,
                    }
            })
            .map(|entry| Self {
                in_project: entry.repository.root == *project,
                key: entry.repository.root,
                name: entry.repository.name,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_trim_and_deduplicate_repository_names() {
        assert_eq!(Scope::parse(None).unwrap(), Scope::Project);
        assert_eq!(Scope::parse(Some(" all ")).unwrap(), Scope::All);
        assert_eq!(
            Scope::parse(Some("one, TWO,One")).unwrap(),
            Scope::Named(BTreeSet::from(["one".to_owned(), "two".to_owned()]))
        );
        for bad in ["", "one,", "all,two", "project,two", "some/path"] {
            assert!(Scope::parse(Some(bad)).is_err(), "{bad}");
        }
    }
}
