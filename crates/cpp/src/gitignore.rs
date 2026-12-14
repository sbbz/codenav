//! `.gitignore` matching for single paths, agreeing with the walk.
//!
//! With `--respect-gitignore`, the full build walks with the `ignore` crate's
//! gitignore filters. The watcher and the build's `--paths-from-stdin` path
//! never walk; they see one path at a time. Both must reach the same answer as
//! the walk, or an incremental update indexes a file a full rebuild would skip.
//!
//! So this asks what the walk asks: descending from the repository top, is any
//! directory on the way down — or the path itself — ignored? At each step the
//! deepest `.gitignore` with an opinion wins (a `!pattern` re-includes), then
//! `.git/info/exclude`, then the user's global excludes. Once a directory is
//! ignored the walk never enters it, so nothing beneath can be re-included.

use ignore::gitignore::Gitignore;
use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};

pub struct GitIgnores {
    /// The repository top: the nearest ancestor of the tree root holding a
    /// `.git`, else the filesystem root, as far up as the walk reads parents.
    top: PathBuf,
    /// Per directory under `top`, its `.gitignore`, loaded on first use.
    dirs: FxHashMap<PathBuf, Option<Gitignore>>,
    exclude: Option<Gitignore>,
    global: Option<Gitignore>,
}

impl GitIgnores {
    /// Matches paths in the tree at `root`, which must exist.
    pub fn new(root: &Path) -> std::io::Result<Self> {
        let root = root.canonicalize()?;
        let top = root
            .ancestors()
            .find(|d| d.join(".git").exists())
            .or_else(|| root.ancestors().last())
            .unwrap_or(root.as_path())
            .to_path_buf();
        let mut g = GitIgnores {
            top,
            dirs: FxHashMap::default(),
            exclude: None,
            global: None,
        };
        g.reload();
        Ok(g)
    }

    /// Forgets every loaded ignore file, after one of them changed.
    pub fn reload(&mut self) {
        self.dirs.clear();
        self.exclude = load(&self.top.join(".git/info/exclude"));
        let (global, _) = Gitignore::global();
        self.global = (!global.is_empty()).then_some(global);
    }

    /// Whether the walk would skip `path`, an absolute path under the
    /// canonical tree root. A path outside the repository is never ignored.
    pub fn is_ignored(&mut self, path: &Path, is_dir: bool) -> bool {
        let Ok(rel) = path.strip_prefix(&self.top) else {
            return false;
        };
        let rel = rel.to_path_buf();
        let n = rel.components().count();
        let mut prefix = PathBuf::new();
        for (i, c) in rel.components().enumerate() {
            prefix.push(c);
            let last = i + 1 == n;
            if self.decide(&prefix, if last { is_dir } else { true }) {
                return true;
            }
        }
        false
    }

    /// One step of the descent: `rel` is relative to `top`.
    fn decide(&mut self, rel: &Path, is_dir: bool) -> bool {
        // Deepest directory first: its `.gitignore` overrides those above.
        let mut dir = rel.parent();
        while let Some(d) = dir {
            let abs = self.top.join(d);
            let gi = self
                .dirs
                .entry(abs.clone())
                .or_insert_with(|| load(&abs.join(".gitignore")));
            if let Some(gi) = gi {
                let under = rel.strip_prefix(d).unwrap_or(rel);
                let m = gi.matched(under, is_dir);
                if m.is_ignore() {
                    return true;
                }
                if m.is_whitelist() {
                    return false;
                }
            }
            dir = d.parent();
        }
        for gi in [&self.exclude, &self.global].into_iter().flatten() {
            let m = gi.matched(rel, is_dir);
            if m.is_ignore() {
                return true;
            }
            if m.is_whitelist() {
                return false;
            }
        }
        false
    }
}

/// Whether a change to `rel` (relative to the tree root) can change what is
/// ignored, so that only a fresh walk can say which files are in the tree.
pub fn is_ignore_file(rel: &Path) -> bool {
    rel.file_name().is_some_and(|f| f == ".gitignore") || rel == Path::new(".git/info/exclude")
}

fn load(path: &Path) -> Option<Gitignore> {
    if !path.is_file() {
        return None;
    }
    let (gi, _) = Gitignore::new(path);
    (!gi.is_empty()).then_some(gi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agrees_with_the_walk() {
        let d = std::env::temp_dir().join(format!("codenav-gitignore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for sub in [".git", "build/gen", "src/out", "keep"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        std::fs::write(d.join(".gitignore"), "build/\n*.gen.c\nkeep/\n").unwrap();
        std::fs::write(d.join("src/.gitignore"), "out/\n!x.gen.c\n").unwrap();
        for f in [
            "src/a.c",
            "src/x.gen.c",
            "src/y.gen.c",
            "src/out/b.c",
            "build/gen/c.h",
            "keep/k.c",
        ] {
            std::fs::write(d.join(f), b"").unwrap();
        }
        let d = d.canonicalize().unwrap();

        let walked: Vec<PathBuf> = ignore::WalkBuilder::new(&d)
            .standard_filters(false)
            .git_ignore(true)
            .git_exclude(true)
            .git_global(true)
            .require_git(false)
            .parents(true)
            .build()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
            .map(|e| e.into_path())
            .filter(|p| p.extension().is_some_and(|x| x == "c" || x == "h"))
            .collect();

        let mut g = GitIgnores::new(&d).unwrap();
        for f in [
            "src/a.c",
            "src/x.gen.c",
            "src/y.gen.c",
            "src/out/b.c",
            "build/gen/c.h",
            "keep/k.c",
        ] {
            let p = d.join(f);
            assert_eq!(
                g.is_ignored(&p, false),
                !walked.contains(&p),
                "{f}: matcher and walk disagree"
            );
        }
        // Spelled out, in case the walk itself changes under us.
        assert!(!g.is_ignored(&d.join("src/a.c"), false));
        assert!(!g.is_ignored(&d.join("src/x.gen.c"), false));
        assert!(g.is_ignored(&d.join("src/y.gen.c"), false));
        assert!(g.is_ignored(&d.join("build/gen/c.h"), false));
        assert!(g.is_ignored(&d.join("src/out/b.c"), false));

        assert!(is_ignore_file(Path::new("src/.gitignore")));
        assert!(is_ignore_file(Path::new(".git/info/exclude")));
        assert!(!is_ignore_file(Path::new("src/a.c")));
    }
}
