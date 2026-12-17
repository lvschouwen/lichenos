//! Naming work by its content: the key of a job is a hash over the worktree as it is now, the command, the environment
//! the command will see and the toolchain. Equal keys mean equal inputs, so a running job can be shared and a green
//! verdict reused. Anything the key cannot see makes it None, and None is never shared or reused.
use crate::model::Work;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Variables a job gets from its caller besides the fixed base: these prefixes, nothing else.
const PASSED: [&str; 4] = ["LICHEN_", "CARGO_", "RUST", "SCCACHE_"];
/// Plumbing of the caller's side, or of the scripts below an outer run: never handed on.
const DROPPED: [&str; 8] = [
    "LICHEN_ORCH_DIR",
    "LICHEN_ORCH_LIMITS",
    "LICHEN_ORCH_OWNER",
    "LICHEN_CHECK_TMP",
    "LICHEN_RAM_GUARDED",
    "LICHEN_HEAVY_TOKEN",
    "CARGO_MAKEFLAGS",
    "LICHEN_LOCK_DIR",
];
/// Always set from the caller, and the same for every job of a user.
const BASE: [&str; 9] =
    ["PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"];

pub fn job_env(vars: impl Iterator<Item = (String, String)>) -> Vec<(String, String)> {
    let mut v: Vec<_> = vars
        .filter(|(k, _)| !DROPPED.contains(&k.as_str()))
        .filter(|(k, _)| BASE.contains(&k.as_str()) || PASSED.iter().any(|p| k.starts_with(p)))
        .collect();
    v.sort();
    v
}

/// A variable that names a file outside the tree (a bench network's credentials): its content is not in the key.
fn opaque(env: &[(String, String)]) -> bool {
    env.iter().any(|(k, v)| k == "LICHEN_WIFI_FILE" || (k.starts_with("LICHEN_") && v.starts_with('/')))
}

fn git(tree: &Path) -> Command {
    let mut c = Command::new("git");
    for k in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_COMMON_DIR", "GIT_PREFIX"] {
        c.env_remove(k);
    }
    c.arg("-C").arg(tree);
    c
}

fn out(c: &mut Command) -> Option<String> {
    let o = c.output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim_end().to_string())
}

pub fn toplevel(dir: &Path) -> Option<PathBuf> {
    out(git(dir).args(["rev-parse", "--show-toplevel"])).map(PathBuf::from)
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The git tree hash of the worktree as it is on disk: committed, changed and untracked files, ignored ones left out.
/// The index and the object store are not touched (a private index and object directory). None when git hides something:
/// assume-unchanged or skip-worktree entries, or a submodule (the hash would see only its commit).
pub fn tree_hash(tree: &Path) -> Option<String> {
    let flags = out(git(tree).args(["ls-files", "-v", "-s"]))?;
    // `-v -s` prints "<tag> <mode> <sha> <stage>\t<path>"
    let hidden = |l: &str| l.starts_with(|c: char| c.is_ascii_lowercase()) || l.starts_with("S ");
    if flags.lines().any(|l| hidden(l) || l.split(' ').nth(1) == Some("160000")) {
        return None;
    }
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = Scratch(std::env::temp_dir().join(format!("lichen-orch-key-{}-{n}", std::process::id())));
    std::fs::create_dir_all(tmp.0.join("objects")).ok()?;
    let index = out(git(tree).args(["rev-parse", "--path-format=absolute", "--git-path", "index"]))?;
    let objects = out(git(tree).args(["rev-parse", "--path-format=absolute", "--git-path", "objects"]))?;
    // start from the real index, so only changed files are read
    std::fs::copy(index, tmp.0.join("index")).ok()?;
    let private = |c: &mut Command| {
        c.env("GIT_INDEX_FILE", tmp.0.join("index"))
            .env("GIT_OBJECT_DIRECTORY", tmp.0.join("objects"))
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &objects);
    };
    let mut add = git(tree);
    private(add.args(["add", "-A", "--", "."]));
    out(&mut add)?;
    let mut write = git(tree);
    private(write.arg("write-tree"));
    out(&mut write)
}

/// A short stable name for a text (unit names of test instances).
pub fn short(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().take(3).map(|b| format!("{b:02x}")).collect()
}

/// The toolchain as the tree selects it, and the user's cargo configuration. Both as the job will see them: from its
/// environment, not from that of the client, the daemon or the shim that happens to ask.
fn toolchain(tree: &Path, env: &[(String, String)]) -> Option<String> {
    let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| PathBuf::from(v));
    // the program itself is looked up in the caller's PATH, so go through env(1) to use the job's
    let mut c = Command::new("/usr/bin/env");
    let rustc = out(c.args(["rustc", "-vV"]).env_clear().envs(env.iter().cloned()).current_dir(tree))?;
    let home = get("CARGO_HOME").or_else(|| Some(get("HOME")?.join(".cargo")))?;
    Some(format!("{rustc}\n{}", std::fs::read_to_string(home.join("config.toml")).unwrap_or_default()))
}

pub fn key(tree: &Path, work: &Work, env: &[(String, String)]) -> Option<String> {
    if opaque(env) {
        return None;
    }
    // forcing a rerun is a wish about this run, not an input of it
    let seen: Vec<_> = env.iter().filter(|(k, _)| !BASE.contains(&k.as_str()) && k != "LICHEN_CHECK_FORCE").collect();
    let parts = [tree_hash(tree)?, toolchain(tree, env)?, serde_json::to_string(&(work, seen)).ok()?];
    let mut h = Sha256::new();
    for p in &parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p);
    }
    Some(h.finalize().iter().take(16).map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Repo(PathBuf);
    impl Repo {
        fn new(name: &str) -> Repo {
            let d = std::env::temp_dir().join(format!("orch-content-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            let r = Repo(d);
            r.git(&["init", "-q"]);
            r.write("a", "1");
            r.write(".gitignore", "ignored\n");
            r.commit();
            r
        }
        fn git(&self, args: &[&str]) {
            let mut c = git(&self.0);
            c.args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"]);
            assert!(c.args(args).output().unwrap().status.success(), "git {args:?}");
        }
        fn commit(&self) {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", "x"]);
        }
        fn write(&self, f: &str, t: &str) {
            std::fs::write(self.0.join(f), t).unwrap();
        }
        fn hash(&self) -> Option<String> {
            tree_hash(&self.0)
        }
    }
    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_hash_follows_what_is_on_disk() {
        let r = Repo::new("disk");
        let clean = r.hash().unwrap();
        assert_eq!(Some(clean.clone()), out(git(&r.0).args(["rev-parse", "HEAD^{tree}"])), "clean = the commit's tree");
        r.write("ignored", "x");
        assert_eq!(r.hash().unwrap(), clean, "ignored files are no input");
        r.write("a", "2");
        let dirty = r.hash().unwrap();
        assert_ne!(dirty, clean);
        r.write("b", "new");
        let untracked = r.hash().unwrap();
        assert_ne!(untracked, dirty);
        assert_eq!(
            out(git(&r.0).args(["status", "--porcelain"])).unwrap(),
            " M a\n?? b",
            "the real index is untouched"
        );
        r.commit();
        assert_eq!(r.hash().unwrap(), untracked, "committing the same content keeps the name");
    }

    #[test]
    fn hidden_edits_have_no_name() {
        for flag in ["--assume-unchanged", "--skip-worktree"] {
            let r = Repo::new(flag);
            r.git(&["update-index", flag, "a"]);
            r.write("a", "2");
            assert_eq!(r.hash(), None, "{flag}");
        }
    }

    #[test]
    fn the_key_sees_the_command_and_the_environment() {
        let r = Repo::new("key");
        let w = |a: &str| Work::Build { args: vec![a.into()] };
        let env = job_env(std::env::vars().filter(|(k, _)| BASE.contains(&k.as_str())));
        let e = |k: &str, v: &str| [env.clone(), vec![(k.to_string(), v.to_string())]].concat();
        let base = key(&r.0, &w("prod"), &env).unwrap();
        assert_eq!(key(&r.0, &w("prod"), &env).unwrap(), base);
        assert_ne!(key(&r.0, &w("check"), &env).unwrap(), base);
        assert_eq!(key(&r.0, &w("prod"), &[]), None, "no toolchain in the job's own environment: no name");
        assert_ne!(key(&r.0, &w("prod"), &e("LICHEN_PIN_BUILD_ID", "x")).unwrap(), base);
        assert_eq!(key(&r.0, &w("prod"), &e("LICHEN_CHECK_FORCE", "1")).unwrap(), base);
        assert_eq!(key(&r.0, &w("prod"), &e("LICHEN_WIFI_FILE", "x")), None);
        assert_eq!(key(&r.0, &w("prod"), &e("LICHEN_C6_MANIFEST", "/tmp/c6.man")), None, "a file outside the tree");
    }

    #[test]
    fn only_the_listed_variables_reach_a_job() {
        let v =
            ["PATH", "LICHEN_X", "AWS_SECRET", "LICHEN_HEAVY_TOKEN", "RUSTFLAGS", "SSH_AUTH_SOCK", "LICHEN_ORCH_DIR"];
        let e = job_env(v.iter().map(|k| (k.to_string(), "1".to_string())));
        assert_eq!(e.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["LICHEN_X", "PATH", "RUSTFLAGS"]);
    }
}
