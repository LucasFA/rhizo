//! `rhizo eval` compared with `nix eval`, on flakes in Git repositories and
//! directories. Skips (and says so) when `nix` is not on `PATH`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rhizo_core::json::{self, Json};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = rhizo_core::nar::remove_tree(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let mut git = Command::new("git");
    git.args(["-c", "user.name=test", "-c", "user.email=test@localhost", "-C"]).arg(dir).args(args);
    let out = git.env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn nix(cwd: &Path, args: &[&str]) -> Result<Json, String> {
    let mut nix = Command::new("nix");
    nix.args(["--extra-experimental-features", "nix-command flakes", "eval", "--json"]);
    let out = nix.args(args).current_dir(cwd).output().unwrap();
    if out.status.success() {
        return Ok(json::parse(&String::from_utf8(out.stdout).unwrap()).unwrap());
    }
    Err(String::from_utf8_lossy(&out.stderr).into_owned())
}

struct Rhizo<'t>(&'t TempDir);

impl Rhizo<'_> {
    /// The value, or the code and message of the error.
    fn eval(&self, cwd: &Path, args: &[&str]) -> Result<Json, (String, String)> {
        let mut rhizo = Command::new(env!("CARGO_BIN_EXE_rhizo"));
        rhizo.args(["eval", "--json"]).args(args).current_dir(cwd);
        let out = rhizo.env("XDG_CACHE_HOME", self.0.0.join("cache")).output().unwrap();
        let line = json::parse(&String::from_utf8(out.stdout).unwrap()).unwrap();
        if let Some(error) = line.get("error") {
            assert_ne!(out.status.code(), Some(0));
            let text = |key| error.get(key).and_then(Json::as_str).unwrap().to_owned();
            return Err((text("code"), text("message")));
        }
        assert_eq!(out.status.code(), Some(0));
        Ok(line.get("value").unwrap().clone())
    }
}

#[test]
fn flakes_as_in_nix() {
    if !Command::new("nix").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return eprintln!("skipping: nix not found");
    }
    let dir = std::env::temp_dir().join(format!("rhizo-eval-command-{}", std::process::id()));
    fs::create_dir_all(dir.join("repo/sub/deep")).unwrap();
    let dir = TempDir(dir.canonicalize().unwrap());
    let (rhizo, repo) = (Rhizo(&dir), dir.0.join("repo"));
    let flake = r#"{ outputs = { self }:
      let drv = name: derivation { inherit name; system = "s"; builder = "/bin/sh"; src = self; file = ./file; };
      in {
        info = builtins.removeAttrs self.sourceInfo [ ];
        files = builtins.attrNames (builtins.readDir self);
        packages = { s.default = drv "default"; s.a.b = drv "ab"; };
        legacyPackages.s = { a.b = 1; a.c = drv "ac"; };
        a = { d = 4; b = 5; };
        "x.y" = 6;
      }; }"#;
    fs::write(repo.join("flake.nix"), flake).unwrap();
    fs::write(repo.join("sub/flake.nix"), flake.replace("./file", "../file")).unwrap();
    fs::write(repo.join("file"), "one").unwrap();
    fs::write(repo.join("untracked"), "").unwrap();

    let compare = |cwd: &Path, args: &[&str]| {
        let (ours, theirs) = (rhizo.eval(cwd, args), nix(cwd, args));
        match (&ours, &theirs) {
            (Ok(a), Ok(b)) => assert_eq!(a.dump(), b.dump(), "{args:?}"),
            (a, b) => panic!("{args:?}: {a:?}, but in Nix {b:?}"),
        }
    };
    let both = |args: &[&str]| compare(&repo, args);
    // A directory without Git.
    both(&[&format!("path:{}#info", repo.display())]);
    both(&[".#files"]);

    git(&repo, &["init", "--quiet"]);
    let (code, message) = rhizo.eval(&repo, &[".#info"]).unwrap_err();
    assert!(code == "build.usage" && message.contains("`git add` it"), "{message}");
    git(&repo, &["add", "flake.nix", "file", "sub"]);
    // No commit yet, a clean tree, and one with changes.
    both(&[".#info"]);
    git(&repo, &["commit", "--quiet", "-m", "one"]);
    git(&repo, &["commit", "--quiet", "--allow-empty", "-m", "two"]);
    for args in [
        &["."][..],
        &[".#info"],
        &[".#files"],
        &["./sub#info"],
        &[".?dir=sub#default.drvPath"],
        &[".#a.b.drvPath"],
        &[".#a.c"],
        &[".#a.d"],
        &[".#.a.b"],
        &[".#\"x.y\""],
    ] {
        // The option has another name there.
        let theirs = nix(&repo, &[args, &["--option", "system", "s"]].concat()).unwrap();
        let ours = rhizo.eval(&repo, &[args, &["--system=s"]].concat()).unwrap();
        assert_eq!(ours.dump(), theirs.dump(), "{args:?}");
    }
    compare(&repo.join("sub/deep"), &["../..#info"]);
    fs::write(repo.join("file"), "two").unwrap();
    both(&[".#info"]);
    fs::remove_file(repo.join("file")).unwrap();
    both(&[".#files"]);

    assert_eq!(rhizo.eval(&repo, &[".#nothing"]).unwrap_err().0, "eval.no-attribute");
    assert_eq!(rhizo.eval(&dir.0, &["."]).unwrap_err().0, "build.usage");
    // Nothing is left behind.
    assert_eq!(fs::read_dir(dir.0.join("cache/rhizo/sources")).unwrap().count(), 0);
}

/// A flake can ask for its own submodules, however it is found.
#[test]
fn submodules_of_the_flake_itself() {
    if !Command::new("nix").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return eprintln!("skipping: nix not found");
    }
    let dir = std::env::temp_dir().join(format!("rhizo-eval-submodules-{}", std::process::id()));
    fs::create_dir_all(dir.join("inner")).unwrap();
    let dir = TempDir(dir.canonicalize().unwrap());
    let (rhizo, root) = (Rhizo(&dir), dir.0.display());
    let commit = |repo: &Path| {
        git(repo, &["add", "."]);
        git(repo, &["commit", "--quiet", "-m", "one"]);
    };
    fs::write(dir.0.join("inner/file"), "inner").unwrap();
    git(&dir.0.join("inner"), &["init", "--quiet"]);
    commit(&dir.0.join("inner"));
    for (name, about) in [("with", "submodules = true;"), ("without", "submodules = false;")] {
        let repo = dir.0.join(name);
        fs::create_dir(&repo).unwrap();
        let flake = r#"{ inputs.self = { ABOUT }; outputs = { self }: {
          all = [ (builtins.readDir ./inner) (removeAttrs self.sourceInfo [ "outPath" ]) self.outPath ]; }; }"#;
        fs::write(repo.join("flake.nix"), flake.replace("ABOUT", about)).unwrap();
        git(&repo, &["init", "--quiet"]);
        let url = format!("file://{root}/inner");
        git(&repo, &["-c", "protocol.file.allow=always", "submodule", "--quiet", "add", &url, "inner"]);
        commit(&repo);
        let compare = |args: &[&str]| {
            let (ours, theirs) = (rhizo.eval(&repo, args), nix(&repo, args));
            assert_eq!(ours.unwrap().dump(), theirs.unwrap().dump(), "{name}: {args:?}");
        };
        let url = format!("git+file://{root}/{name}");
        compare(&[".#all"]);
        for more in ["", "?submodules=0", "?submodules=1", "?ref=HEAD", "?ref=HEAD&submodules=0"] {
            compare(&[&format!("{url}{more}#all")]);
        }
        // An option and its value are one word for us.
        let expr = format!("(builtins.getFlake \"{url}?ref=HEAD\").all");
        let ours = rhizo.eval(&repo, &["--impure", &format!("--expr={expr}")]).unwrap();
        assert_eq!(ours.dump(), nix(&repo, &["--impure", "--expr", &expr]).unwrap().dump());
        fs::write(repo.join("inner/file"), "changed").unwrap();
        compare(&[".#all"]);
        fs::write(repo.join("flake.nix"), flake.replace("ABOUT", about) + "\n").unwrap();
        compare(&[".#all"]);
        fs::write(repo.join("flake.nix"), flake.replace("ABOUT", "other = true;")).unwrap();
        assert!(nix(&repo, &[".#all"]).is_err());
        assert_eq!(rhizo.eval(&repo, &[".#all"]).unwrap_err().0, "eval.flake-lock");
    }
}

/// What a server is told about who asks, with several `netrc` files.
#[test]
fn passwords_as_in_nix() {
    use std::io::{Read, Write};
    if !Command::new("nix").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return eprintln!("skipping: nix not found");
    }
    let dir = std::env::temp_dir().join(format!("rhizo-eval-netrc-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let dir = TempDir(dir.canonicalize().unwrap());
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (heard, asked) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in server.incoming() {
            let (mut stream, mut request) = (stream.unwrap(), Vec::new());
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                if stream.read(&mut byte).unwrap() == 0 {
                    break;
                }
                request.push(byte[0]);
            }
            let request = String::from_utf8(request).unwrap();
            let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
            // `/away/…` leads to the other name of this server.
            let answer = match path.strip_prefix("/away") {
                Some(rest) => format!("302 Found\r\nLocation: http://localhost:{port}{rest}"),
                None => "200 OK".to_owned(),
            };
            let more = "Content-Length: 0\r\nConnection: close\r\n\r\n";
            let is_auth = |line: &&str| line.to_lowercase().starts_with("authorization:");
            let who = request.lines().find(is_auth).and_then(|line| line.split_once(' ')).map(|(_, v)| v);
            // Before the answer, since whoever asked stops when it has that.
            heard.send(who.map(str::to_owned)).unwrap();
            write!(stream, "HTTP/1.1 {answer}\r\n{more}").unwrap();
        }
    });
    let mut n = 0;
    for netrc in [
        "",
        "machine 127.0.0.1 login a password b",
        "machine 127.0.0.1\n  login a\n  password b\nmachine 127.0.0.1 login c password d",
        "machine example.org login a password b\ndefault login c password d",
        "machine LOCALHOST login a password b",
        "machine localhost password only",
        "# machine 127.0.0.1 login no password no\nmachine 127.0.0.1 login \"a b\" password \"c\\\"d\"",
        "macdef x\nmachine 127.0.0.1 login a password b\n\nmachine 127.0.0.1 login c password #d",
        "machine 127.0.0.1 login a account x password b",
    ] {
        fs::write(dir.0.join("netrc"), netrc).unwrap();
        for host in ["127.0.0.1", "localhost", "127.0.0.1/away"] {
            let mut who = Vec::new();
            for mut command in [Command::new("nix"), Command::new(env!("CARGO_BIN_EXE_rhizo"))] {
                n += 1;
                let (host, path) =
                    host.split_once('/').map_or((host, String::new()), |(h, p)| (h, format!("/{p}")));
                let expr =
                    format!("builtins.readFile (builtins.fetchurl \"http://{host}:{port}{path}/{n}\")");
                command.args(["eval", "--impure", "--json"]);
                match n % 2 {
                    1 => command.args(["--extra-experimental-features", "nix-command", "--expr", &expr]),
                    _ => command.arg(format!("--expr={expr}")),
                };
                let config = format!("netrc-file = {}", dir.0.join("netrc").display());
                command.env("NIX_CONFIG", config).env("XDG_CACHE_HOME", dir.0.join("cache"));
                let out = command.env("NO_PROXY", "*").env("no_proxy", "*").output().unwrap();
                assert!(out.status.success(), "{netrc}: {}", String::from_utf8_lossy(&out.stderr));
                who.push(asked.try_iter().collect::<Vec<_>>());
            }
            assert_eq!(who[1], who[0], "{host} with {netrc:?}: ours, Nix's");
        }
    }
}

#[test]
fn files_and_expressions() {
    let dir = std::env::temp_dir().join(format!("rhizo-eval-files-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let dir = TempDir(dir.canonicalize().unwrap());
    let rhizo = Rhizo(&dir);
    fs::write(dir.0.join("f.nix"), "{ x ? 1 }: { a = { b = x; }; c = [ ./f.nix ]; }").unwrap();
    let value = |args: &[&str]| rhizo.eval(&dir.0, args).map(|v| v.dump());
    assert_eq!(value(&["--file=f.nix", "a"]).unwrap(), r#"{"b":1}"#);
    assert_eq!(value(&["--file=f.nix", "a.b"]).unwrap(), "1");
    assert_eq!(value(&["--expr=(import ./f.nix { x = 2; }).a.b"]).unwrap(), "2");
    assert_eq!(value(&["--expr=1 +"]).unwrap_err().0, "eval.syntax");
    assert_eq!(value(&["--expr=x"]).unwrap_err().0, "eval.error");
    assert_eq!(value(&["--expr=throw \"x\""]).unwrap_err().0, "eval.throw");
    assert_eq!(value(&["--file=f.nix", "b"]).unwrap_err().0, "eval.no-attribute");
    assert_eq!(value(&["--file=f.nix", "--expr=1"]).unwrap_err().0, "cli.input");
}
