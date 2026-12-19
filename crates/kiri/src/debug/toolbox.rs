//! Kiri's debug toolbox: made on the engine the first time it is needed, from
//! Alpine's release minirootfs (pinned, `cli_pins.rs`) and packages apk
//! checks, then kept in the engine's image store.

use std::io;
use std::process::Stdio;

use sha2::{Digest, Sha256};

use super::{
    BUILDING, LABEL, LOCKED, Lock, MADE, Made, archive, check_signals, commit, docker, drop_image, image_id, make, now, output, put, random_name, record, recorded, run_bounded, spawn, turn, wait,
};
use crate::cli_pins::{DEBUG_ALPINE, DEBUG_ALPINE_LAYERS, DEBUG_PACKAGES, alpine_minirootfs_url};

/// `.invalid` never resolves: a missing toolbox is never pulled.
pub(super) const REPOSITORY: &str = "kiri.invalid/debug-toolbox";
pub(super) const TOOLBOX_LABEL: &str = "dev.kiri.toolbox";
/// Keeps what `pkg` installs between sessions, where the toolbox looks for it.
const VOLUME: &str = "kiri-debug-tools";
pub(super) const TOOLS_MOUNT: &str = "kiri-debug-tools:/kiri-tools";
const PKG: &str = include_str!("pkg.sh");
const MISE_CONFIG: &str = include_str!("toolbox-mise.toml");
/// The session's shell's: a command that isn't there offers its package.
const BASHRC: &str = include_str!("bashrc");
/// The toolbox's environment. The mise lines keep it from reading anything of
/// the folder it is run from, which in a session is the target's.
const ENVIRONMENT: &[&str] = &[
    // The volume's tools last: one never takes the place of the toolbox's own.
    "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/kiri-tools/bin",
    "MISE_DATA_DIR=/kiri-tools/mise",
    "MISE_CACHE_DIR=/kiri-tools/cache",
    "MISE_STATE_DIR=/kiri-tools/mise-state",
    "MISE_CONFIG_DIR=/etc/kiri",
    "MISE_SYSTEM_CONFIG_DIR=/etc/kiri",
    "MISE_GLOBAL_CONFIG_FILE=/etc/kiri/mise.toml",
    "MISE_OVERRIDE_CONFIG_FILENAMES=/etc/kiri/mise.toml",
    "MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES=none",
    "MISE_CEILING_PATHS=/",
    "MISE_YES=1",
    "MISE_HIDE_UPDATE_WARNING=1",
];
/// Run in the base with the packages as its arguments. The indexes are fetched
/// once and not kept, but for which package has which command: `pkg` offers
/// from that with no network.
const BUILD: &str = r#"set -o pipefail
apk update && apk upgrade && apk add "$@" &&
for index in /var/cache/apk/APKINDEX.*.tar.gz; do tar -xzOf "$index" APKINDEX || exit; done |
awk -F: '$1=="P"{p=$2} $1=="p"{n=split(substr($0,3),a," "); for(i=1;i<=n;i++) if (a[i] ~ /^cmd:/) {c=substr(a[i],5); sub(/[<>=~].*/,"",c); print c, p}}' |
sort -u >/etc/kiri/commands || exit
[ "$(wc -l </etc/kiri/commands)" -ge 5000 ] || { echo "kiri: Alpine's index gave no table of commands" >&2; exit 1; }
rm -rf /var/cache/apk/* &&
# In the image, for a pod's user that may not make it.
ln -sn /proc/1/root /target"#;

/// The Alpine release and what is made of it: a change to either is a new tag.
fn tag() -> String {
    let recipe = Sha256::digest([BUILD, DEBUG_PACKAGES, PKG, MISE_CONFIG, BASHRC, &ENVIRONMENT.join("\n")].join("\n"));
    let recipe: String = recipe.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{DEBUG_ALPINE}-{recipe}")
}

fn reference() -> String {
    format!("{REPOSITORY}:{}", tag())
}

/// Alpine's name of the engine's architecture, and the base layer expected.
fn arch_of(engine: &str) -> Result<(&'static str, &'static str), String> {
    let found = DEBUG_ALPINE_LAYERS.iter().find(|(name, ..)| *name == engine);
    found.map(|&(_, arch, layer)| (arch, layer)).ok_or_else(|| format!("the debug toolbox is built for x86-64 and arm64 engines, not {engine:?}: use --toolbox IMAGE"))
}

fn check_layers(inspect: &[u8], layer: &str) -> Result<(), String> {
    let layers: Vec<String> = serde_json::from_slice(inspect).unwrap_or_default();
    if layers == [format!("sha256:{layer}")] {
        return Ok(());
    }
    Err(format!("refusing to build the debug toolbox: what was downloaded is not Alpine {DEBUG_ALPINE}'s release (layers {layers:?}, expected sha256:{layer})"))
}

/// The toolbox's name, once it is there. `anew` makes it again.
pub(super) fn ensure(anew: bool) -> io::Result<String> {
    let toolbox = reference();
    if !anew && image_id(&toolbox)?.is_some() {
        return Ok(toolbox);
    }
    let _turn = turn(BUILDING, "build of the toolbox")?;
    // The one waited for has made it.
    if !anew && image_id(&toolbox)?.is_some() {
        return Ok(toolbox);
    }
    let engine = output(&["version", "--format", "{{.Server.Arch}}"])?;
    let (arch, layer) = arch_of(String::from_utf8_lossy(&engine).trim()).map_err(io::Error::other)?;
    let why = if anew { "as asked" } else { "the first time only" };
    say!("kiri: building the debug toolbox from Alpine {DEBUG_ALPINE}, {why} (about 33 MB to download, 84 MB stored)");
    let url = alpine_minirootfs_url(DEBUG_ALPINE, arch);
    // What the build leaves untagged is nobody's once its turn is over.
    let locked = format!("LABEL {LOCKED}={BUILDING}");
    let import = || -> io::Result<Made> {
        let made = format!("LABEL {MADE}={}", now());
        let base = make(&["import", "--change", &format!("LABEL {LABEL}=base"), "--change", &made, "--change", &locked, &url]).map(Made::Image);
        let base = base.map_err(|e| {
            io::Error::other(format!("could not fetch Alpine, which the toolbox is built from: {e}\nkiri: try again once dl-cdn.alpinelinux.org can be reached, or use --toolbox IMAGE"))
        })?;
        record(base.id());
        check_signals()?;
        check_layers(&output(&["image", "inspect", "--format", "{{json .RootFS.Layers}}", base.id()])?, layer).map_err(io::Error::other)?;
        Ok(base)
    };

    let (name, label) = (random_name(), format!("{LABEL}=build"));
    // Another session's sweep must not take it between apk and the commit.
    let _lock = Lock::new(&name);
    let create = |base: &Made| {
        let age = format!("{MADE}={}", now());
        let mut args = vec!["create", "--name", &name, "--label", &label, "--label", &age, base.id(), "/bin/sh", "-c", BUILD, "kiri-debug-toolbox"];
        args.extend(DEBUG_PACKAGES.split_whitespace());
        make(&args).map(Made::Container)
    };
    let mut base = import()?;
    let builder = match create(&base) {
        Ok(builder) => builder,
        // An image imported while the engine makes another container can be one
        // it then never creates from. Removed and imported again, it can.
        Err(_) => {
            check_signals()?;
            drop(base);
            base = import()?;
            create(&base)?
        }
    };
    check_signals()?;
    let files = [("usr/local/bin/pkg", 0o755, Some(PKG.as_bytes())), ("etc/kiri/", 0o755, None), ("etc/kiri/mise.toml", 0o644, Some(MISE_CONFIG.as_bytes())), ("etc/kiri/bashrc", 0o644, Some(BASHRC.as_bytes()))];
    put(builder.id(), archive(&files)?)?;
    if !run_shown(builder.id())? {
        return Err(io::Error::other(
            "could not install the toolbox's packages from dl-cdn.alpinelinux.org (see above): try again once it can be reached, or use --toolbox IMAGE",
        ));
    }
    let label = format!("LABEL {TOOLBOX_LABEL}={}", tag());
    // Without the builder's label, containers of the toolbox are nobody's.
    let unmarked = format!("LABEL {LABEL}=");
    let age = format!("LABEL {MADE}={}", now());
    let environment: Vec<String> = ENVIRONMENT.iter().map(|variable| format!("ENV {variable}")).collect();
    let mut args = vec!["commit", "--change", &label, "--change", &unmarked, "--change", &age, "--change", &locked, "--change", "CMD [\"/bin/sh\"]"];
    args.extend(environment.iter().flat_map(|line| ["--change", line]));
    args.push(builder.id());
    // Untagged first: a session interrupted while this commits keeps nothing,
    // and --rebuild then keeps the toolbox there was. `sweep` takes what a
    // killed one left.
    let built = Made::Image(commit(&args)?);
    check_signals()?;
    let previous = image_id(&toolbox)?;
    // The one this takes the name from, if any, goes once it has.
    output(&["tag", built.id(), &toolbox])?;
    if let Some(previous) = previous.filter(|previous| previous != built.id() && recorded()(previous)) {
        drop_image(&previous);
    }
    // It has its name now: not to be removed by its id.
    std::mem::forget(built);
    drop((builder, base));
    remove_older(&toolbox);
    Ok(toolbox)
}

/// Starts a container made for one job, what it says on standard error, as
/// standard output is the command's. Whether it succeeded.
fn run_shown(container: &str) -> io::Result<bool> {
    let mut start = docker(&["start", "-a", container])?;
    start.stdin(Stdio::null()).stdout(io::stderr());
    let status = wait(&mut spawn(&mut start)?)?;
    check_signals()?;
    Ok(status.success())
}

/// The volume sessions keep tools in, labelled so it can be told apart. An
/// engine that refuses, as it is there already, changes nothing.
pub(super) fn volume() {
    let _ = run_bounded(&["volume", "create", "--label", "dev.kiri.tools=", VOLUME]);
}

/// `--tools`: installs them before the session, in a container of its own, on
/// the default network: the target may have none.
pub(super) fn install(toolbox: &str, tools: &[String]) -> io::Result<()> {
    say!("kiri: installing {} before the session", tools.join(" "));
    let (name, label, age) = (random_name(), format!("{LABEL}=build"), format!("{MADE}={}", now()));
    let mut args = vec!["create", "--rm", "--name", &name, "--label", &label, "--label", &age, "-v", TOOLS_MOUNT, toolbox, "pkg", "install"];
    args.extend(tools.iter().map(String::as_str));
    let installer = Made::Container(make(&args)?);
    check_signals()?;
    if !run_shown(installer.id())? {
        return Err(io::Error::other("could not install the tools (see above)"));
    }
    Ok(())
}

/// Whether `tag` is one a build gives (`release-recipe`), or a load into the
/// node (`release-recipe-id`): `Some(true)` for the latter.
pub(super) fn tag_kind(tag: &str) -> Option<bool> {
    let hex = |s: &str, length| s.len() == length && s.bytes().all(|b| b.is_ascii_hexdigit());
    let mut parts = tag.split('-');
    let (release, recipe) = (parts.next()?, parts.next()?);
    let loaded = match (parts.next(), parts.next()) {
        (None, _) => false,
        (Some(id), None) if hex(id, 12) => true,
        _ => return None,
    };
    (release.starts_with(|c: char| c.is_ascii_digit()) && hex(recipe, 8)).then_some(loaded)
}

/// Removes the toolboxes Kiri made of older recipes, never by force: one in
/// use stays until a later build. Untagged ones are `sweep`'s.
fn remove_older(current: &str) {
    let keep = image_id(current).ok().flatten();
    let filter = format!("label={TOOLBOX_LABEL}");
    let Ok(list) = output(&["image", "ls", "-a", "--no-trunc", "--filter", &filter, "--format", "{{.ID}} {{.Repository}} {{.Tag}}"]) else { return };
    let ours = recorded();
    for (id, repository, tag) in String::from_utf8_lossy(&list).lines().filter_map(|l| {
        let mut words = l.split(' ');
        Some((words.next()?, words.next()?, words.next()?))
    }) {
        // A name of another shape is someone's own, on Kiri's image or not.
        if keep.as_deref() == Some(id) || repository != REPOSITORY || tag_kind(tag).is_none() || !ours(id) {
            continue;
        }
        drop_image(&format!("{repository}:{tag}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_base_is_the_repos_alpine_release_and_pinned_per_architecture() {
        let script = include_str!("../../../../scripts/kiri-linux.sh");
        assert!(script.contains(&format!("alpine-minirootfs-{DEBUG_ALPINE}-$arch.tar.gz")), "scripts/kiri-linux.sh pins another release");
        assert_eq!(
            alpine_minirootfs_url(DEBUG_ALPINE, "aarch64"),
            "https://dl-cdn.alpinelinux.org/alpine/v3.24/releases/aarch64/alpine-minirootfs-3.24.3-aarch64.tar.gz"
        );
        for (engine, alpine) in [("amd64", "x86_64"), ("arm64", "aarch64")] {
            let (arch, layer) = arch_of(engine).unwrap();
            assert_eq!(arch, alpine);
            assert!(layer.len() == 64 && layer.bytes().all(|b| b.is_ascii_hexdigit()), "{layer}");
        }
        for other in ["arm", "riscv64", "x86_64", ""] {
            assert!(arch_of(other).unwrap_err().contains("--toolbox"), "{other}");
        }
    }

    /// `bash -c script`, with `bin` first on `PATH`: its status and what it
    /// printed, both streams.
    #[cfg(target_os = "linux")]
    fn bash(bin: &std::path::Path, script: &str, args: &[&str]) -> (i32, String) {
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let out = std::process::Command::new("bash").args(["-c", &format!("exec 2>&1\n{script}"), "test"]).args(args).env("PATH", path).output().unwrap();
        (out.status.code().unwrap(), String::from_utf8_lossy(&out.stdout).into_owned())
    }

    #[cfg(target_os = "linux")]
    fn stub(dir: &std::path::Path, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(dir.join(name), format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(dir.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_table_of_commands_is_made_from_the_index_or_the_build_fails() {
        let dir = super::super::tests::scripts_folder();
        let at = dir.display().to_string();
        stub(&dir, "apk", "exit 0");
        let build = BUILD.replace("/var/cache/apk", &format!("{at}/cache")).replace("/etc/kiri/commands", &format!("{at}/commands")).replace(" /target", &format!(" {at}/target"));
        let index = |packages: u32| {
            let body: String = (0..packages).map(|n| format!("P:pkg{n}\np:so:x=1 cmd:tool{n}=1.0-r0\n\n")).collect();
            std::fs::create_dir_all(dir.join("cache")).unwrap();
            std::fs::write(dir.join("APKINDEX"), format!("P:bind-tools\np:cmd:dig=9 cmd:nsupdate\n\n{body}")).unwrap();
            format!("rm -f '{at}/target'\ntar -czf '{at}/cache/APKINDEX.1.tar.gz' -C '{at}' APKINDEX\n{build}")
        };
        let (code, out) = bash(&dir, &index(5000), &[]);
        assert_eq!(code, 0, "{out}");
        let table = std::fs::read_to_string(dir.join("commands")).unwrap();
        assert!(table.lines().count() == 5002 && table.contains("dig bind-tools\nnsupdate bind-tools\n"), "{}", &table[..200]);
        assert!(!dir.join("cache/APKINDEX.1.tar.gz").exists());
        for (script, what) in [(index(20), "gave no table"), (format!("rm -rf '{at}/cache'\n{build}"), "APKINDEX")] {
            let (code, out) = bash(&dir, &script, &[]);
            assert!(code != 0 && out.contains(what), "{code} {out}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pkg_which_says_what_install_would_take() {
        let dir = super::super::tests::scripts_folder();
        let at = dir.display().to_string();
        // What mise's registry answers to: nothing for a plugin-only name.
        stub(
            &dir,
            "mise",
            r#"case $3 in ripgrep | bottom | yq) echo "aqua:x/$3" ;; python | node | ruby | java) echo "core:$3" ;; tokei) echo aqua:XAMPPRocky/tokei ;; yarn) echo aqua:yarnpkg/berry ;; tmux) ;; *) exit 1 ;; esac"#,
        );
        let table = "awk gawk\ndig bind-tools\nmail mailutils\nmail s-nail\nncdu ncdu\nncdu ncdu2\npostgres postgresql17\npostgres postgresql18\npsql postgresql18-client\nrg ripgrep\nsqlite3 sqlite\ntmux tmux\nruby ruby\ntokei tokei\nyarn yarn\njava java-common\n";
        std::fs::write(dir.join("commands"), table).unwrap();
        let pkg = PKG.replace("tools=/kiri-tools", &format!("tools={at}/tools")).replace("table=/etc/kiri/commands", &format!("table={at}/commands"));
        std::fs::write(dir.join("pkg"), pkg).unwrap();
        let which = |name: &str| bash(&dir, &format!("bash '{at}/pkg' which \"$1\""), &[name]);
        for (name, want) in [
            ("dig", "apk bind-tools"),
            ("ncdu", "apk ncdu"),
            ("tmux", "apk tmux"),
            ("psql", "apk postgresql18-client"),
            ("sqlite3", "apk sqlite"),
            ("rg", "mise ripgrep"),
            ("python3", "mise python"),
            ("yq", "mise yq"),
            // What mise has but can't give ready to run here.
            ("ruby", "apk ruby"),
            ("tokei", "apk tokei"),
            ("yarn", "apk yarn"),
            ("java", "apk openjdk21"),
            ("mail", "several mailutils s-nail"),
            ("postgres", "several postgresql17 postgresql18"),
        ] {
            assert_eq!(which(name), (0, format!("{want}\n")), "{name}");
        }
        // Package names that are no command's, unknown ones, and no names at all.
        for name in ["ripgrep", "sqlite", "nodejs", "bottom", "nosuch", "-rf", "a b", "a/b", "a\x1bb", "caf\u{e9}", "", &"a".repeat(65)] {
            assert_eq!(which(name), (1, String::new()), "{name:?}");
        }
        assert!(!dir.join("tools").exists(), "a lookup writes nothing");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_a_builds_or_a_loads_name_is_kiris() {
        assert_eq!(tag_kind(&tag()), Some(false));
        assert_eq!(tag_kind(&format!("{}-0123456789ab", tag())), Some(true));
        for theirs in ["mine", "latest", "3.24.3", "3.24.3-mine", "v3-0123abcd", "3.24.3-0123abcd-dev", "3.24.3-0123abcd-0123456789ab-x", "<none>"] {
            assert_eq!(tag_kind(theirs), None, "{theirs}");
        }
    }

    #[test]
    fn only_the_pinned_base_layer_passes() {
        assert!(check_layers(br#"["sha256:ab"]"#, "ab").is_ok());
        for other in [&br#"["sha256:cd"]"#[..], br#"["sha256:ab","sha256:ab"]"#, b"[]", b"null", b""] {
            assert!(check_layers(other, "ab").unwrap_err().contains("refusing"), "{other:?}");
        }
    }
}
