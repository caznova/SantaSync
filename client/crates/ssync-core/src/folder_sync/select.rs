use crate::{Result, SsyncError};

/// Root-relative rules; `*` and `?` match within one component and `**`
/// matches zero or more components. A matched directory includes its subtree.
#[derive(Clone, Default)]
pub struct Selection {
    include: Vec<Pattern>,
    exclude: Vec<Pattern>,
}

#[derive(Clone)]
pub(super) struct Pattern(Vec<Vec<char>>);

impl Pattern {
    pub(super) fn new(text: &str) -> Result<Self> {
        let parts: Vec<_> = text.split('/').collect();
        if text.len() > 1024
            || parts.len() > 128
            || parts
                .iter()
                .any(|p| matches!(*p, "" | "." | "..") || p.contains('\0'))
        {
            return Err(SsyncError::InvalidArgument(
                "invalid folder selection pattern".into(),
            ));
        }
        Ok(Self(
            parts.into_iter().map(|p| p.chars().collect()).collect(),
        ))
    }

    // NFA over path components: a completed pattern admits all descendants.
    pub(super) fn matches(&self, path: &str, prefix: bool) -> bool {
        let mut states = vec![false; self.0.len() + 1];
        states[0] = true;
        for part in path.split('/') {
            for (i, p) in self.0.iter().enumerate() {
                if p == &['*', '*'] {
                    states[i + 1] |= states[i];
                }
            }
            if states[self.0.len()] {
                return true;
            }
            let mut next = vec![false; states.len()];
            for (i, p) in self.0.iter().enumerate() {
                if states[i] {
                    if p == &['*', '*'] {
                        next[i] = true;
                    } else if component(p, part) {
                        next[i + 1] = true;
                    }
                }
            }
            states = next;
        }
        for (i, p) in self.0.iter().enumerate() {
            if p == &['*', '*'] {
                states[i + 1] |= states[i];
            }
        }
        states[self.0.len()] || (prefix && states.into_iter().any(|s| s))
    }
}

fn component(pattern: &[char], text: &str) -> bool {
    let text: Vec<_> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star = None;
    while t < text.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, t));
                p += 1;
            }
            Some(c) if *c == '?' || *c == text[t] => {
                p += 1;
                t += 1;
            }
            _ => match star {
                Some((at, end)) => {
                    p = at + 1;
                    t = end + 1;
                    star = Some((at, t));
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

impl Selection {
    pub fn new(include: &[String], exclude: &[String]) -> Result<Self> {
        let compile = |rules: &[String]| {
            rules
                .iter()
                .map(|p| Pattern::new(p))
                .collect::<Result<Vec<_>>>()
        };
        Ok(Self {
            include: compile(include)?,
            exclude: compile(exclude)?,
        })
    }

    pub(super) fn excluded(&self, path: &str) -> bool {
        path.split('/')
            .any(|s| matches!(s, ".git" | "node_modules" | ".DS_Store"))
            || self.exclude.iter().any(|p| p.matches(path, false))
    }

    pub(super) fn includes(&self, path: &str) -> bool {
        !self.excluded(path)
            && (self.include.is_empty() || self.include.iter().any(|p| p.matches(path, false)))
    }

    pub(super) fn may_descend(&self, path: &str) -> bool {
        self.include.is_empty() || self.include.iter().any(|p| p.matches(path, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_relative_and_globstar() {
        let s = Selection::new(&["work/**/set?".into()], &["**/*.tmp".into()]).unwrap();
        for p in ["work/set1", "work/a/b/set2/file", "work/set3/nested/file"] {
            assert!(s.includes(p), "{p}");
        }
        for p in [
            "outside/set1",
            "work/a/file",
            "work/set4/skip.tmp",
            "work/set7/.git/config",
        ] {
            assert!(!s.includes(p), "{p}");
        }
        assert!(s.may_descend("work/a"));
        assert!(!s.may_descend("other/a"));
    }
}
