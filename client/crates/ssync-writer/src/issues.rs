//! Reports can contain the entire collection (e.g. an unreadable folder record).
//! Keep ancestors once, as in the scan, and expand one diagnostic at a time.
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ffi::{OsStr, OsString},
    fmt,
    ops::Index,
    path::PathBuf,
    sync::{Arc, OnceLock},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathIssue {
    pub path: PathBuf,
    pub reason: String,
}
impl PathIssue {
    pub(crate) fn new(path: impl Into<PathBuf>, e: impl fmt::Display) -> Self {
        Self {
            path: path.into(),
            reason: e.to_string(),
        }
    }
}

#[derive(Default)]
pub struct PathIssues {
    tree: Option<Arc<crate::source::Tree>>,
    parents: Vec<(usize, Arc<OsStr>)>,
    // Allocate a child map only for directories which are themselves parents.
    edges: HashMap<usize, HashMap<Arc<OsStr>, usize>>,
    rows: Vec<Row>,
    reasons: HashSet<Arc<str>>,
    // Most rows have a single reason. Allocate more slots only for collisions by path.
    extra: HashMap<usize, BTreeSet<Arc<str>>>,
}
enum IssuePath {
    Owned { parent: usize, leaf: OsString },
    Scanned(usize),
}
struct Row {
    path: IssuePath,
    reason: Arc<str>,
    scan_dir: usize,
    indexed: OnceLock<Box<PathIssue>>,
}
impl PathIssues {
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
    pub fn iter(&self) -> impl ExactSizeIterator<Item = PathIssue> + '_ {
        (0..self.rows.len()).map(|i| self.expand(i))
    }
    fn expand(&self, i: usize) -> PathIssue {
        let mut reason = self.rows[i].reason.to_string();
        if let Some(extra) = self.extra.get(&i) {
            for part in extra {
                reason.push_str("; ");
                reason.push_str(part);
            }
        }
        // A scan-catalog read error keeps the row and its reason; the error replaces the path.
        let path = self.path(&self.rows[i]).unwrap_or_else(|e| {
            reason.push_str(&format!("; scan path unavailable: {e}"));
            PathBuf::new()
        });
        PathIssue { path, reason }
    }
    fn path(&self, row: &Row) -> crate::Result<PathBuf> {
        let IssuePath::Owned { parent, leaf } = &row.path else {
            let IssuePath::Scanned(index) = row.path else {
                unreachable!()
            };
            return self
                .tree
                .as_ref()
                .expect("scan diagnostics own scan")
                .relative(index);
        };
        let mut names = vec![leaf.as_os_str()];
        let mut i = *parent;
        while i != 0 {
            let (parent, name) = &self.parents[i - 1];
            names.push(name);
            i = *parent;
        }
        Ok(names.into_iter().rev().collect())
    }
    pub(crate) fn entry(&mut self, tree: &Arc<crate::source::Tree>, index: usize, reason: String) {
        self.tree.get_or_insert_with(|| tree.clone());
        self.rows.push(Row {
            path: IssuePath::Scanned(index),
            reason: intern(&mut self.reasons, reason),
            scan_dir: usize::MAX,
            indexed: OnceLock::new(),
        });
    }
    pub(crate) fn push(&mut self, issue: PathIssue) {
        self.push_scan(usize::MAX, issue);
    }
    pub(crate) fn push_scan(&mut self, scan_dir: usize, issue: PathIssue) {
        let mut parent = 0;
        let mut names = issue.path.components().map(|c| c.as_os_str()).peekable();
        let mut leaf = OsString::new();
        while let Some(name) = names.next() {
            if names.peek().is_none() {
                leaf = name.into();
                break;
            }
            if let Some(&index) = self.edges.get(&parent).and_then(|edges| edges.get(name)) {
                parent = index;
            } else {
                let name: Arc<OsStr> = name.into();
                let index = self.parents.len() + 1;
                self.parents.push((parent, name.clone()));
                self.edges.entry(parent).or_default().insert(name, index);
                parent = index;
            }
        }
        self.rows.push(Row {
            path: IssuePath::Owned { parent, leaf },
            reason: intern(&mut self.reasons, issue.reason),
            scan_dir,
            indexed: OnceLock::new(),
        });
    }
    // Stream durable predecessors. The auxiliary index holds fixed-size hashes,
    // never every expanded path; verify the path before merging a diagnostic.
    pub(crate) fn merge<E>(
        &mut self,
        issues: impl Iterator<Item = Result<PathIssue, E>>,
    ) -> crate::Result<()>
    where
        crate::Error: From<E>,
    {
        let mut index = None;
        let hash = |path: &std::path::Path| blake3::hash(path.as_os_str().as_encoded_bytes());
        for issue in issues {
            let issue = issue?;
            let index = match &mut index {
                Some(index) => index,
                None => index.insert(
                    self.rows
                        .iter()
                        .enumerate()
                        .map(|(i, row)| Ok((hash(&self.path(row)?), i)))
                        .collect::<crate::Result<HashMap<_, _>>>()?,
                ),
            };
            let key = hash(&issue.path);
            if let Some(&i) = index.get(&key)
                && self.path(&self.rows[i])? == issue.path
            {
                let row = &mut self.rows[i];
                if row.reason.as_ref() != issue.reason
                    && self
                        .extra
                        .entry(i)
                        .or_default()
                        .insert(intern(&mut self.reasons, issue.reason))
                {
                    row.indexed.take();
                }
            } else {
                index.insert(key, self.rows.len());
                self.push(issue);
            }
        }
        Ok(())
    }

    /// Add a folder sequence to scan-time errors and reclassify special files under
    /// a blocked subtree. The ordinary (no damage) path never rebuilds the lists.
    pub(crate) fn blocked(&mut self, skipped: &mut Self, seq: impl Fn(usize) -> Option<u64>) {
        for row in &mut self.rows {
            if row.scan_dir != usize::MAX
                && let Some(seq) = seq(row.scan_dir)
            {
                row.reason = intern(
                    &mut self.reasons,
                    format!("seq {seq}: folder record unavailable; {}", row.reason),
                );
            }
        }
        let old = std::mem::take(skipped);
        for (i, row) in old.rows.iter().enumerate() {
            let mut issue = old.expand(i);
            if let Some(seq) = seq(row.scan_dir) {
                issue.reason = format!("seq {seq}: folder record unavailable; {}", issue.reason);
                self.push(issue);
            } else {
                skipped.push(issue);
            }
        }
    }
}
fn intern(pool: &mut HashSet<Arc<str>>, reason: String) -> Arc<str> {
    if let Some(s) = pool.get(reason.as_str()) {
        return s.clone();
    }
    let s: Arc<str> = reason.into();
    pool.insert(s.clone());
    s
}
impl Index<usize> for PathIssues {
    type Output = PathIssue;
    fn index(&self, i: usize) -> &PathIssue {
        let row = &self.rows[i];
        row.indexed.get_or_init(|| Box::new(self.expand(i)))
    }
}
impl fmt::Debug for PathIssues {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_sequences_at_one_path() {
        let n: usize = std::env::var("SSYNC_TEST_DIAGNOSES")
            .ok()
            .map(|s| s.parse().unwrap())
            .unwrap_or(256);
        let mut issues = PathIssues::default();
        let reason =
            |i| format!("seq {i}: pending record unavailable or unauthenticated (use --repair)");
        issues
            .merge(
                (0..n)
                    .chain(0..n)
                    .map(|i| Ok::<_, crate::Error>(PathIssue::new("one", reason(i)))),
            )
            .unwrap();
        assert_eq!(issues.len(), 1);
        let parts: HashSet<_> = issues[0].reason.split("; ").collect();
        assert_eq!(issues[0].reason.split("; ").count(), n);
        assert!((0..n).all(|i| parts.contains(reason(i).as_str())));
        let retained: usize = issues.reasons.iter().map(|s| s.len()).sum();
        assert!(
            retained <= issues[0].reason.len(),
            "{retained} interned bytes for {} output bytes",
            issues[0].reason.len()
        );
    }

    /// Run this test alone under /usr/bin/time to measure the diagnostic store
    /// independently of the CLI's fixed-size password derivation high-water mark.
    #[test]
    #[ignore = "damage diagnostics RSS measurement"]
    fn deep_failed_pairs() {
        let n: usize = std::env::var("SSYNC_DAMAGE_PAIRS")
            .ok()
            .map(|s| s.parse().unwrap())
            .unwrap_or(500_000);
        let prefix: PathBuf = (0..10).map(|i| format!("{}{i}", "x".repeat(240))).collect();
        let mut issues = PathIssues::default();
        for i in 0..n {
            let leaf = prefix.join(format!("d-{i:06}"));
            let reason = format!(
                "seq {}: folder record unavailable or unauthenticated (use --repair)",
                i / 1000 + 1
            );
            issues.push(PathIssue::new(&leaf, &reason));
            issues.push(PathIssue::new(leaf.join("p"), &reason));
        }
        assert_eq!(issues.len(), 2 * n);
        assert_eq!(issues.parents.len(), 10 + n);
        assert_eq!(issues.iter().last().unwrap().path.file_name().unwrap(), "p");
    }
}
