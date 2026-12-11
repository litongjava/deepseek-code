//! Route fake gh by argv. Real git can push only over file transport in this fixture.
use super::*;

pub(super) const URL: &str = "https://git.example/org/upstream/pull/66";

pub(super) fn git(f: &Fake, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(f.cwd())
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

pub(super) fn set(f: &Fake, file: &str, value: Value) {
    std::fs::write(f.path(file), value.to_string()).unwrap();
}

pub(super) fn fixture() -> Fake {
    let f = Fake::new();
    git(&f, &["init", "-b", "feat/test"]);
    git(&f, &["commit", "--allow-empty", "-m", "root"]);
    git(&f, &["init", "--bare", "bare.git"]);
    for (key, val) in [
        ("protocol.allow", "never"),
        ("protocol.file.allow", "always"),
        ("remote.origin.url", "https://proxy.invalid/somewhere"),
    ] {
        git(&f, &["config", "--local", key, val]);
    }
    for url in [
        "git@git.example:dev/fork.git",
        "https://git.example/dev/fork.git",
    ] {
        git(
            &f,
            &[
                "config",
                "--local",
                "--add",
                &format!("url.{}.insteadOf", f.path("bare.git").display()),
                url,
            ],
        );
    }
    set(
        &f,
        "repo",
        json!({"nameWithOwner":"dev/fork","isFork":true,"parent":{"owner":{"login":"org"},"name":"upstream"},"defaultBranchRef":{"name":"trunk"},"url":"https://git.example/dev/fork"}),
    );
    set(&f, "prs", json!([]));
    set(&f, "root", json!([]));
    set(
        &f,
        "cmp",
        json!({"ahead_by":1,"behind_by":0,"commits":["root"],"files":[]}),
    );
    f.write(r##"#!/bin/sh
set -eu
printf '%s\n' "$*" >> calls
case "$1 $2" in
 'repo view') case "$3" in --json) cat repo;; git.example/*) echo '{"defaultBranchRef":{"name":"main"}}';; *) exit 1;; esac;;
 'auth status') [ ! -f unauth ] && echo '{"hosts":{"git.example":[{"active":true,"state":"success","login":"dev"}]}}';;
 'config get') [ "$4 $5" = '--host git.example' ]; if [ -f https ]; then echo https; else echo ssh; fi;;
 'pr list') cat prs;;
 'pr create') cat > submitted; printf '%s\n' "$@" > create-argv
   # Record what the remote branch pointed to at submission time.
   git --git-dir=bare.git rev-parse --verify refs/heads/feat/test > at-create 2>/dev/null || :
   if [ -f disconnected ]; then echo 'connection reset by peer' >&2; exit 1; fi
   echo 'https://git.example/org/upstream/pull/66';;
 'pr view') cat detail;;
 'api --hostname') [ "$3" = git.example ]; case "$4" in
   repos/dev/fork/branches/*) if [ -f remote-error ]; then echo 'HTTP 503' >&2; exit 1; fi
      if [ ! -f remote ]; then echo 'gh: Branch not found (HTTP 404)' >&2; exit 1; fi; cat remote;;
   */compare/*) cat cmp;;
   */contents) cat root;;
   */contents/.GitHub) cat dotgithub;;
   */contents/.GitHub/Pull_Request_Template.MD) cat template;;
   */contents/Docs) cat docs;;
   */contents/Docs/Contributing.md) cat contributing;;
   *) exit 1;; esac;;
 *) exit 1;; esac
"##.into());
    let sha = git(&f, &["rev-parse", "HEAD"]);
    set(
        &f,
        "detail",
        json!({"number":66,"state":"OPEN","isDraft":true,"headRefName":"feat/test","baseRefName":"main","headRefOid":sha,"body":"not in the result"}),
    );
    f
}

pub(super) fn text(f: &Fake, path: &str) -> String {
    std::fs::read_to_string(f.path(path)).unwrap()
}

pub(super) fn create_input() -> Value {
    json!({"operation":"pr_create","title":"Test PR","body":"A literal body\n--draft ✓","draft":true})
}
