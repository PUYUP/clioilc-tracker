use crate::reader::WatchRoot;
use std::path::Path;

/// The directories being read, canonicalized and without duplicates (a
/// profile symlinked to another, or `$CLAUDE_CONFIG_DIR` naming one that is
/// also found by name, is read once, under the label seen first).
#[derive(Debug, Default, Clone)]
pub struct Roots {
    list: Vec<WatchRoot>,
}

impl Roots {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds the roots that exist and are not known yet; returns them, with
    /// their canonical path. Missing ones are left for a later call.
    pub fn add(&mut self, found: impl IntoIterator<Item = WatchRoot>) -> Vec<WatchRoot> {
        let mut added = Vec::new();
        for root in found {
            // Platform watchers report canonical paths (e.g. /private/var on
            // macOS); canonicalize so paths can be made relative to the root.
            let Ok(dir) = root.dir.canonicalize() else {
                continue;
            };
            if !dir.is_dir() || self.list.iter().any(|r| r.dir == dir) {
                continue;
            }
            let root = WatchRoot::new(dir, root.profile);
            self.list.push(root.clone());
            added.push(root);
        }
        added
    }

    /// The root `path` is under (the deepest one, should roots nest) and
    /// the path relative to it.
    pub fn resolve<'p>(&self, path: &'p Path) -> Option<(&WatchRoot, &'p Path)> {
        self.list
            .iter()
            .filter_map(|r| path.strip_prefix(&r.dir).ok().map(|rel| (r, rel)))
            .max_by_key(|(r, _)| r.dir.components().count())
    }

    pub fn iter(&self) -> impl Iterator<Item = &WatchRoot> {
        self.list.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("clioilc-roots-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn skips_missing_and_duplicate_roots() {
        let a = tmp("a");
        let mut roots = Roots::new();
        let added = roots.add([
            WatchRoot::new(a.clone(), None),
            WatchRoot::new(a.join("."), Some("dup".into())),
            WatchRoot::new(a.join("missing"), Some("x".into())),
        ]);
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].profile, None);
        // Appears later: picked up then.
        std::fs::create_dir_all(a.join("missing")).unwrap();
        assert_eq!(
            roots
                .add([WatchRoot::new(a.join("missing"), Some("x".into()))])
                .len(),
            1
        );
        assert!(roots.add([WatchRoot::new(a.clone(), None)]).is_empty());
        std::fs::remove_dir_all(&a).unwrap();
    }

    #[test]
    fn resolves_to_the_deepest_root() {
        let a = tmp("b");
        std::fs::create_dir_all(a.join("inner")).unwrap();
        let mut roots = Roots::new();
        roots.add([
            WatchRoot::new(a.clone(), None),
            WatchRoot::new(a.join("inner"), Some("inner".into())),
        ]);
        let canon = a.canonicalize().unwrap();
        let file = canon.join("inner/p/s.jsonl");
        let (root, rel) = roots.resolve(&file).unwrap();
        assert_eq!(root.profile.as_deref(), Some("inner"));
        assert_eq!(rel, Path::new("p/s.jsonl"));
        let (root, _) = roots.resolve(&canon.join("q/s.jsonl")).unwrap();
        assert_eq!(root.profile, None);
        assert!(roots.resolve(Path::new("/elsewhere/s.jsonl")).is_none());
        std::fs::remove_dir_all(&a).unwrap();
    }
}
