use std::path::Path;

use ignore::gitignore::{Gitignore, GitignoreBuilder};

pub enum ScopeMatcher {
    All,
    Prefix(String),
    Glob(Box<Gitignore>),
    Invalid,
}

pub(crate) fn is_glob(scope: &str) -> bool {
    scope.contains(['*', '?', '[', '{'])
}

impl ScopeMatcher {
    pub fn new(scope: Option<&str>) -> Self {
        let Some(scope) = scope else { return Self::All };
        let scope = scope.replace('\\', "/");
        let scope = scope.trim_matches('/');
        if scope.is_empty() {
            return Self::All;
        }
        if !is_glob(scope) {
            return Self::Prefix(scope.to_ascii_lowercase());
        }
        let mut builder = GitignoreBuilder::new("");
        builder.allow_unclosed_class(false);
        match builder
            .case_insensitive(true)
            .and_then(|b| b.add_line(None, &format!("/{scope}")))
            .and_then(|b| b.build())
        {
            Ok(matcher) => Self::Glob(Box::new(matcher)),
            Err(_) => Self::Invalid,
        }
    }

    pub fn matches(&self, path: &str) -> bool {
        match self {
            Self::All => true,
            Self::Prefix(prefix) => {
                path.get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
                    && matches!(path.as_bytes().get(prefix.len()), None | Some(b'/'))
            }
            Self::Glob(glob) => glob.matched(Path::new(path), false).is_ignore(),
            Self::Invalid => false,
        }
    }
}
