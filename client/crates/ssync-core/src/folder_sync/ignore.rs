//! `.ssyncignore`: gitignore-like line rules composed with [`Selection`].
#![forbid(unsafe_code)]

use crate::folder_sync::select::Pattern;

/// Ordered ignore rules; the last matching rule wins (gitignore semantics).
#[derive(Default)]
pub struct IgnoreRules {
    rules: Vec<Rule>,
}

struct Rule {
    negated: bool,
    dir_only: bool,
    pattern: Pattern,
}

/// Staging/temporary artifacts are never tracked, whatever the rules say.
pub fn always_ignored(path: &str) -> bool {
    path.split('/')
        .any(|part| part.starts_with(".ssyncignore.tmp") || part.starts_with(".ssync-stage-"))
}

impl IgnoreRules {
    /// Read `<root>/.ssyncignore` when present.
    pub fn load(root: &std::path::Path) -> std::io::Result<Self> {
        match std::fs::read(root.join(".ssyncignore")) {
            Ok(bytes) => Ok(Self::parse(&String::from_utf8_lossy(&bytes))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub fn parse(text: &str) -> Self {
        let mut rules = Vec::new();
        for line in text.lines() {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (negated, line) = match line.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let (dir_only, line) = match line.strip_suffix('/') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            if line.is_empty() {
                continue;
            }
            // Unanchored patterns match at any depth: prepend `**/`.
            let (anchored, line) = match line.strip_prefix('/') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let text = if anchored || line.contains('/') {
                line.to_string()
            } else {
                format!("**/{line}")
            };
            if let Ok(pattern) = Pattern::new(&text) {
                rules.push(Rule {
                    negated,
                    dir_only,
                    pattern,
                });
            }
        }
        Self { rules }
    }

    /// Rule-based decision for one root-relative path.
    pub fn ignored(&self, path: &str, is_dir: bool) -> bool {
        let mut ignored = false;
        for rule in &self.rules {
            let matched = if rule.dir_only && !is_dir {
                let mut ancestor_matched = false;
                let mut search = path;
                while let Some((dir, _)) = search.rsplit_once('/') {
                    if rule.pattern.matches(dir, false) {
                        ancestor_matched = true;
                        break;
                    }
                    search = dir;
                }
                ancestor_matched
            } else {
                rule.pattern.matches(path, false)
            };
            if matched {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gitignore_line_rules() {
        let rules = IgnoreRules::parse(
            "# comment\n\n*.ext\ndir/\n/anchored\n**/deep\n!keep.ext\n!dir/keep\n",
        );
        assert!(rules.ignored("a/b/file.ext", false));
        assert!(rules.ignored("dir/inner/file.txt", false));
        assert!(rules.ignored("dir", true));
        assert!(!rules.ignored("dir", false), "dir/ does not match a file");
        assert!(rules.ignored("anchored", false));
        assert!(!rules.ignored("sub/anchored", false), "/ is root-anchored");
        assert!(rules.ignored("x/y/deep/file", false));
        assert!(!rules.ignored("keep.ext", false), "negation wins");
        assert!(!rules.ignored("dir/keep", false));
        assert!(!rules.ignored("other.txt", false));

        let anchored_dir = IgnoreRules::parse("/build/\n");
        assert!(anchored_dir.ignored("build", true));
        assert!(anchored_dir.ignored("build/a.o", false));
        assert!(anchored_dir.ignored("build/sub/deep/a.o", false));
        assert!(!anchored_dir.ignored("src/build/a.o", false));
    }

    #[test]
    fn staging_files_always_ignored() {
        assert!(always_ignored("a/.ssyncignore.tmp1"));
        assert!(always_ignored(".ssync-stage-123/file"));
        assert!(!always_ignored("a/file.txt"));
    }
}
