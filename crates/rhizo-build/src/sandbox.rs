//! Running a derivation's builder in a bubblewrap sandbox that looks like
//! Nix's: uid 1000 (`nixbld`), gid 100, hostname `localhost`, a minimal
//! `/dev`, `/proc`, `/build` as the working directory, a synthetic `/etc`,
//! the sandbox shell at `/bin/sh`, and in `/nix/store` only the build's
//! input closure (read-only) plus room for its outputs. Only fixed-output
//! derivations get the network.
//!
//! Everything the sandbox adds beyond the `.drv` (the bwrap version and the
//! `/bin/sh` file) is recorded as provenance next to each output, because
//! the sandbox is an input the derivation hash doesn't capture.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use rhizo_core::derivation::Derivation;
use rhizo_core::narinfo::NarInfo;
use rhizo_core::store_path::IngestionMethod;
use rhizo_core::store_root::StoreRoot;
use rhizo_core::{StorePath, hash, nar, nixbase32};

use crate::BuildError;
use crate::host::Settings;
use crate::kill::Group;
use crate::resolve;
use rhizo_core::json::{self, Json};

use crate::attrs_sh::attrs_sh;
use crate::export_graph;
use crate::scan::RefScanner;

/// The sandbox's fixed facts, which go into provenance.
#[derive(Debug, Clone)]
pub struct Sandbox {
    pub bwrap: PathBuf,
    pub bwrap_version: String,
    /// The store path holding `/bin/sh`, and the file within it.
    pub shell: Option<(StorePath, String)>,
    pub systems: BTreeSet<String>,
    pub features: BTreeSet<String>,
    pub cores: usize,
}

/// Features that need more from the sandbox than being allowed.
const UNSUPPORTED_FEATURES: [&str; 2] = ["uid-range", "recursive-nix"];

/// Where bubblewrap is, or else its name.
pub fn bwrap() -> PathBuf {
    std::env::var_os("RHIZO_BWRAP")
        .map(PathBuf::from)
        .or_else(|| option_env!("RHIZO_BWRAP").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("bwrap"))
}

impl Sandbox {
    /// Finds bwrap: `$RHIZO_BWRAP`, the path the package was built with,
    /// or `bwrap` on `PATH`.
    pub fn detect(host: Settings) -> Result<Self, BuildError> {
        let bwrap = bwrap();
        let out = Command::new(&bwrap)
            .arg("--version")
            .output()
            .map_err(|e| BuildError::Host(format!("cannot run {}: {e}", bwrap.display())))?;
        let bwrap_version = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let Settings { shell, systems, mut features } = host;
        features.retain(|f| !UNSUPPORTED_FEATURES.contains(&f.as_str()));
        Ok(Self { bwrap, bwrap_version, shell, systems, features, cores })
    }

    /// Fails if this machine cannot build `drv`: it is for another system,
    /// or needs a system feature that is missing here.
    pub fn check(&self, drv_path: &StorePath, drv: &Derivation) -> Result<(), BuildError> {
        let list = |xs: &BTreeSet<String>| xs.iter().map(String::as_str).collect::<Vec<_>>().join(", ");
        let refuse = |why: String| Err(BuildError::Unsupported(format!("cannot build {drv_path}: {why}")));
        if let Some(name) = drv.builder.strip_prefix("builtin:") {
            return match name {
                "fetchurl" => Ok(()),
                _ => refuse(format!("rhizo has no builtin builder {name:?}")),
            };
        }
        if !self.systems.contains(&drv.platform) {
            return refuse(format!(
                "it is for {}, and this machine builds {}",
                drv.platform,
                list(&self.systems)
            ));
        }
        let required: BTreeSet<String> = match structured_attrs(drv_path, drv)? {
            Some(m) => m
                .get("requiredSystemFeatures")
                .and_then(Json::as_array)
                .into_iter()
                .flatten()
                .filter_map(|f| f.as_str().map(str::to_owned))
                .collect(),
            None => drv
                .env
                .get("requiredSystemFeatures")
                .map(|v| v.split_whitespace().map(str::to_owned).collect())
                .unwrap_or_default(),
        };
        let missing: BTreeSet<String> = required.difference(&self.features).cloned().collect();
        if !missing.is_empty() {
            return refuse(format!(
                "it needs the system features {}, and this machine has {}",
                list(&missing),
                list(&self.features)
            ));
        }
        Ok(())
    }
}

/// One derivation to build.
pub struct BuildJob<'a> {
    pub drv_path: &'a StorePath,
    pub drv: &'a Derivation,
    pub outputs: &'a BTreeMap<String, StorePath>,
    /// The closure of the declared inputs: what references are scanned for.
    pub inputs: &'a BTreeSet<StorePath>,
    /// What the builder can see in /nix/store: the inputs plus the sandbox
    /// shell's closure.
    pub visible: &'a BTreeSet<StorePath>,
    /// Where the builder's process is added while it runs.
    pub builders: &'a Group,
}

const PASSWD: &str = "root:x:0:0:Nix build user:/build:/noshell\n\
                      nixbld:x:1000:100:Nix build user:/build:/noshell\n\
                      nobody:x:65534:65534:Nobody:/:/noshell\n";
const GROUP: &str = "root:x:0:\nnixbld:!:100:\nnogroup:x:65534:\n";
const HOSTS: &str = "127.0.0.1 localhost\n::1 localhost\n";

/// The derivation's structured attributes, if it uses them.
fn structured_attrs(
    drv_path: &StorePath,
    drv: &Derivation,
) -> Result<Option<BTreeMap<String, Json>>, BuildError> {
    let Some(j) = drv.env.get("__json") else { return Ok(None) };
    match json::parse(j) {
        Ok(Json::Object(m)) => Ok(Some(m)),
        Ok(_) => Err(BuildError::Unsupported(format!("{drv_path}: __json is not an object"))),
        Err(e) => Err(BuildError::Unsupported(format!("{drv_path}: __json: {e}"))),
    }
}

/// The builder's environment, built the way Nix's `initEnv` does: defaults;
/// then the derivation's variables (unless it uses structured attributes,
/// which go to `.attrs.json` and `.attrs.sh` instead); then the
/// build-directory variables; then, for fixed outputs, the impure variables.
fn environment(
    job: &BuildJob,
    sb: &Sandbox,
    store: &StoreRoot,
    top: &Path,
) -> Result<BTreeMap<String, String>, BuildError> {
    let drv = job.drv;
    let unsupported = |what: &str| BuildError::Unsupported(format!("{}: {what}", job.drv_path));
    let structured = structured_attrs(job.drv_path, drv)?;
    let mut env = BTreeMap::from([
        ("PATH".to_owned(), "/path-not-set".to_owned()),
        ("HOME".to_owned(), "/homeless-shelter".to_owned()),
        ("NIX_STORE".to_owned(), "/nix/store".to_owned()),
        ("NIX_BUILD_CORES".to_owned(), sb.cores.to_string()),
    ]);
    if structured.is_none() {
        if let Some(spec) = drv.env.get("exportReferencesGraph") {
            for (file, text) in export_graph::files(spec, job.inputs, store).map_err(|e| unsupported(&e))? {
                fs::write(top.join("build").join(file), text)?;
            }
        }
        let pass_as_file: BTreeSet<&str> =
            drv.env.get("passAsFile").map(|v| v.split_whitespace().collect()).unwrap_or_default();
        for (k, v) in &drv.env {
            if pass_as_file.contains(k.as_str()) {
                let file = format!(".attr-{}", nixbase32::encode(&hash::sha256(k)));
                fs::write(top.join("build").join(&file), v)?;
                env.insert(format!("{k}Path"), format!("/build/{file}"));
            } else {
                env.insert(k.clone(), v.clone());
            }
        }
    }
    for k in ["NIX_BUILD_TOP", "TMPDIR", "TEMPDIR", "TMP", "TEMP", "PWD"] {
        env.insert(k.to_owned(), "/build".to_owned());
    }
    let fixed = drv.fixed_output()?.is_some();
    if fixed {
        env.insert("NIX_OUTPUT_CHECKED".into(), "1".into());
        let impure: Vec<String> = match &structured {
            Some(m) => match m.get("impureEnvVars") {
                Some(Json::Array(xs)) => xs
                    .iter()
                    .filter_map(|x| if let Json::String(s) = x { Some(s.clone()) } else { None })
                    .collect(),
                _ => Vec::new(),
            },
            None => drv
                .env
                .get("impureEnvVars")
                .map(|v| v.split_whitespace().map(str::to_owned).collect())
                .unwrap_or_default(),
        };
        for k in impure {
            if let Ok(v) = std::env::var(&k) {
                env.insert(k, v);
            }
        }
    }
    env.insert("NIX_LOG_FD".into(), "2".into());
    env.insert("TERM".into(), "xterm-256color".into());

    if let Some(mut attrs) = structured {
        let outputs = job.outputs.iter().map(|(o, p)| (o.clone(), Json::String(p.to_string()))).collect();
        attrs.insert("outputs".into(), Json::Object(outputs));
        if let Some(spec) = attrs.get("exportReferencesGraph").cloned() {
            attrs.extend(export_graph::attrs(&spec, job.inputs, store).map_err(|e| unsupported(&e))?);
        }
        fs::write(top.join("build/.attrs.json"), Json::Object(attrs.clone()).dump())?;
        fs::write(top.join("build/.attrs.sh"), attrs_sh(&attrs))?;
        env.insert("NIX_ATTRS_JSON_FILE".into(), "/build/.attrs.json".into());
        env.insert("NIX_ATTRS_SH_FILE".into(), "/build/.attrs.sh".into());
    }
    Ok(env)
}

fn bwrap_args(job: &BuildJob, sb: &Sandbox, store: &StoreRoot, top: &Path, fixed: bool) -> Vec<String> {
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let mut a: Vec<String> = Vec::new();
    let mut push = |xs: &[&str]| a.extend(xs.iter().map(|x| x.to_string()));
    if fixed {
        // Fixed outputs are checked by hash, so they may use the network.
        push(&["--unshare-user", "--unshare-ipc", "--unshare-pid", "--unshare-uts", "--unshare-cgroup-try"]);
    } else {
        push(&["--unshare-all"]);
    }
    push(&["--uid", "1000", "--gid", "100", "--hostname", "localhost"]);
    push(&["--die-with-parent", "--new-session", "--clearenv"]);
    push(&["--bind", &s(&top.join("store")), "/nix/store"]);
    for p in job.visible {
        let real = s(&store.real_path(p));
        let inner = p.to_string();
        push(&["--ro-bind", &real, &inner]);
    }
    push(&["--bind", &s(&top.join("build")), "/build"]);
    push(&["--dev", "/dev", "--proc", "/proc", "--perms", "1777", "--tmpfs", "/tmp"]);
    for f in ["passwd", "group"] {
        push(&["--ro-bind", &s(&top.join("etc").join(f)), &format!("/etc/{f}")]);
    }
    if fixed {
        for f in ["resolv.conf", "services", "hosts"] {
            let host = format!("/etc/{f}");
            push(&["--ro-bind-try", &host, &host]);
        }
    } else {
        push(&["--ro-bind", &s(&top.join("etc/hosts")), "/etc/hosts"]);
    }
    if sb.features.contains("kvm") {
        push(&["--dev-bind-try", "/dev/kvm", "/dev/kvm"]);
    }
    if let Some((p, sub)) = &sb.shell {
        let real = store.real_path(p).join(sub);
        push(&["--ro-bind", &s(&real), "/bin/sh"]);
    }
    push(&["--chdir", "/build"]);
    a
}

/// Runs the builder in the sandbox, with its output going to `on_log` and
/// the log file.
fn run_builder(
    store: &StoreRoot,
    sb: &Sandbox,
    job: &BuildJob,
    top: &Path,
    fixed: bool,
    mut on_log: impl FnMut(&str) + Send,
) -> Result<(), BuildError> {
    let env = environment(job, sb, store, top)?;

    let log_dir = store.var_dir().join("logs");
    fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join(format!("{}.log", job.drv_path.base_name()));
    let mut tries = 0;
    let status = loop {
        let mut cmd = Command::new(&sb.bwrap);
        cmd.args(bwrap_args(job, sb, store, top, fixed));
        for (k, v) in &env {
            cmd.arg("--setenv").arg(k).arg(v);
        }
        cmd.arg("--").arg(&job.drv.builder).args(&job.drv.args);
        let log = Arc::new(Mutex::new(File::create(&log_path)?));
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child =
            cmd.spawn().map_err(|e| BuildError::Host(format!("cannot run {}: {e}", sb.bwrap.display())))?;
        job.builders.add(child.id());
        let on_log = Mutex::new(&mut on_log);
        let (out, err) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
        std::thread::scope(|scope| {
            for stream in [Box::new(out) as Box<dyn io::Read + Send>, Box::new(err)] {
                let (log, on_log) = (Arc::clone(&log), &on_log);
                scope.spawn(move || {
                    for line in BufReader::new(stream).split(b'\n').map_while(Result::ok) {
                        let line = String::from_utf8_lossy(&line);
                        let _ = writeln!(log.lock().expect("log lock"), "{line}");
                        (on_log.lock().expect("log callback lock"))(&line);
                    }
                });
            }
        });
        job.builders.remove(child.id());
        let status = child.wait()?;
        tries += 1;
        if status.success() || tries == 5 || !is_busy(&log_path) {
            break status;
        }
        std::thread::sleep(Duration::from_millis(20 << tries));
    };
    if !status.success() {
        let log = fs::read_to_string(&log_path).unwrap_or_default();
        let tail: Vec<&str> = log.lines().rev().take(25).collect();
        let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
        return Err(BuildError::BuildFailed {
            drv: job.drv_path.to_string(),
            status: status.to_string(),
            log: log_path,
            tail,
        });
    }
    Ok(())
}

/// Whether the builder didn't start because its file is still open for
/// writing. After a download that happens for a moment, if another thread
/// starts a program meanwhile: until that runs, it has our open files too.
fn is_busy(log: &Path) -> bool {
    let log = fs::read_to_string(log).unwrap_or_default();
    log.starts_with("bwrap: execvp ")
        && log.trim_end().ends_with(": Text file busy")
        && log.lines().count() == 1
}

/// The builder that `<nix/fetchurl.nix>` uses: downloads `url` into `out`,
/// unpacking it as a NAR if `unpack` is set. As it is only for fixed
/// outputs, whatever it fetches is checked afterwards.
fn fetchurl(job: &BuildJob, dir: &Path) -> Result<(), String> {
    let attr = |k: &str| job.drv.env.get(k).map(String::as_str);
    if job.drv.fixed_output().map_err(|e| e.to_string())?.is_none() {
        return Err("only for fixed-output derivations".into());
    }
    let url = attr("url").ok_or("no url")?;
    let body = resolve::client().get(url).map_err(|e| e.to_string())?;
    let mut body = body.ok_or_else(|| format!("{url}: not found"))?;
    let out = dir.join(job.outputs["out"].base_name());
    if attr("unpack") == Some("1") {
        let compression = if url.ends_with(".xz") { "xz" } else { "none" };
        let mut nar = rhizo_cache::decompress(compression, body).map_err(|e| e.to_string())?;
        nar::restore(&mut nar, &out).map_err(|e| format!("{url}: {e}"))?;
    } else {
        let mut file = File::create(&out).map_err(|e| e.to_string())?;
        io::copy(&mut body, &mut file).map_err(|e| format!("{url}: {e}"))?;
    }
    if attr("executable") == Some("1") {
        fs::set_permissions(&out, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Runs the builder, then checks, canonicalizes, scans and registers every
/// output. Returns their validity records.
pub fn build(
    store: &StoreRoot,
    sb: &Sandbox,
    job: &BuildJob,
    on_log: impl FnMut(&str) + Send,
) -> Result<Vec<NarInfo>, BuildError> {
    store.prepare()?;
    let base = job.drv_path.base_name();
    let top = store.var_dir().join("builds").join(&base);
    nar::remove_tree(&top)?;
    for d in ["build", "store", "etc"] {
        fs::create_dir_all(top.join(d))?;
    }
    fs::write(top.join("etc/passwd"), PASSWD)?;
    fs::write(top.join("etc/group"), GROUP)?;
    fs::write(top.join("etc/hosts"), HOSTS)?;
    for out in job.outputs.values() {
        if !store.is_valid(out) {
            nar::remove_tree(&store.real_path(out))?;
        }
    }
    let fixed = job.drv.fixed_output()?.is_some();
    if job.drv.builder == "builtin:fetchurl" {
        fetchurl(job, &top.join("store")).map_err(|e| BuildError::Output {
            drv: job.drv_path.to_string(),
            reason: format!("builtin:fetchurl: {e}"),
        })?;
    } else {
        run_builder(store, sb, job, &top, fixed, on_log)?;
    }

    // Move outputs into the store root while they are still writable (moving
    // a directory to another parent needs write access to it), then put them
    // in store form there. Until registered they are not valid, and a later
    // run removes them.
    let built = |o: &StorePath| store.real_path(o);
    for (name, out) in job.outputs {
        let src = top.join("store").join(out.base_name());
        if fs::symlink_metadata(&src).is_err() {
            return Err(BuildError::Output {
                drv: job.drv_path.to_string(),
                reason: format!("builder did not produce output {name:?} ({out})"),
            });
        }
        fs::rename(&src, built(out))?;
        canonicalize(&built(out))?;
    }
    if let Some(fo) = job.drv.fixed_output()? {
        check_fixed_output(&built(&job.outputs["out"]), fo.method, fo.algo, fo.hash_hex)
            .map_err(|reason| BuildError::Output { drv: job.drv_path.to_string(), reason })?;
    }

    // How the path of a fixed output follows from its contents.
    let ca = job.drv.fixed_output()?.and_then(|fo| {
        let method = if fo.method == IngestionMethod::Recursive { "r:" } else { "" };
        Some(format!("fixed:{method}{}:{}", fo.algo, nixbase32::encode(&hash::from_hex(fo.hash_hex)?)))
    });

    // Scan every output against the inputs and all outputs.
    let candidates: Vec<&StorePath> = job.inputs.iter().chain(job.outputs.values()).collect();
    let mut infos = BTreeMap::new();
    for out in job.outputs.values() {
        let mut scanner = RefScanner::new(candidates.iter().copied());
        nar::dump(&built(out), &mut scanner)?;
        let (nar_hash, nar_size, refs) = scanner.finish();
        infos.insert(
            out.clone(),
            NarInfo {
                store_path: out.clone(),
                url: String::new(),
                compression: "none".into(),
                file_hash: None,
                file_size: None,
                nar_hash,
                nar_size,
                references: refs.into_iter().collect(),
                deriver: Some(base.clone()),
                sigs: Vec::new(),
                ca: ca.clone(),
            },
        );
    }

    // Register outputs that only refer to valid paths first; outputs can
    // refer to each other but not in a cycle.
    let mut registered = Vec::new();
    let prov_dir = store.var_dir().join("provenance");
    fs::create_dir_all(&prov_dir)?;
    while !infos.is_empty() {
        let ready: Vec<StorePath> = infos
            .iter()
            .filter(|(p, i)| i.references.iter().all(|r| r == *p || !infos.contains_key(r)))
            .map(|(p, _)| p.clone())
            .collect();
        if ready.is_empty() {
            return Err(BuildError::Output {
                drv: job.drv_path.to_string(),
                reason: "outputs refer to each other in a cycle".into(),
            });
        }
        for p in ready {
            let info = infos.remove(&p).expect("ready output");
            fs::write(prov_dir.join(format!("{}.json", p.base_name())), provenance(job, sb))?;
            store.register(&info)?;
            registered.push(info);
        }
    }
    nar::remove_tree(&top)?;
    Ok(registered)
}

fn provenance(job: &BuildJob, sb: &Sandbox) -> String {
    let shell = sb.shell.as_ref().map_or("null".to_owned(), |(p, sub)| format!("\"{p}/{sub}\""));
    format!(
        "{{\"drv\":\"{}\",\"system\":\"{}\",\"sandbox\":{{\"tool\":\"{}\",\"binSh\":{shell},\"cores\":{}}}}}\n",
        job.drv_path, job.drv.platform, sb.bwrap_version, sb.cores
    )
}

/// Puts a build output into store form: read-only, executable bit kept,
/// setuid and setgid dropped, modification times 1. Only regular files,
/// directories and symlinks may appear.
pub fn canonicalize(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Ok(());
    }
    let t = UNIX_EPOCH + Duration::from_secs(1);
    let times = fs::FileTimes::new().set_accessed(t).set_modified(t);
    if ft.is_dir() {
        // Make sure we can descend and edit, then lock down afterwards.
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        for e in fs::read_dir(path)? {
            canonicalize(&e?.path())?;
        }
        let d = File::open(path)?;
        d.set_times(times)?;
        d.set_permissions(fs::Permissions::from_mode(0o555))
    } else if ft.is_file() {
        let exec = meta.permissions().mode() & 0o100 != 0;
        fs::set_permissions(path, fs::Permissions::from_mode(0o644))?;
        let f = File::options().write(true).open(path)?;
        f.set_times(times)?;
        f.set_permissions(fs::Permissions::from_mode(if exec { 0o555 } else { 0o444 }))
    } else {
        Err(io::Error::other(format!("{}: not a regular file, directory or symlink", path.display())))
    }
}

/// Checks a fixed output against the hash its derivation declares.
fn check_fixed_output(
    path: &Path,
    method: IngestionMethod,
    algo: &str,
    want_hex: &str,
) -> Result<(), String> {
    if method == IngestionMethod::Flat && !fs::symlink_metadata(path).map_err(|e| e.to_string())?.is_file() {
        return Err("flat fixed output is not a regular file".into());
    }
    let unsupported = || format!("unsupported fixed-output hash algorithm {algo}");
    let mut hasher = hash::Hasher::new(algo).ok_or_else(unsupported)?;
    match method {
        IngestionMethod::Recursive => nar::dump(path, &mut hasher),
        _ => File::open(path).and_then(|mut f| io::copy(&mut f, &mut hasher)).map(|_| ()),
    }
    .map_err(|e| e.to_string())?;
    let got = hash::hex(&hasher.finish());
    if got != want_hex {
        let m = match method {
            IngestionMethod::Recursive => "r:",
            _ => "",
        };
        return Err(format!(
            "hash mismatch in fixed output: wanted {m}{algo}:{want_hex}, got {m}{algo}:{got}"
        ));
    }
    Ok(())
}
